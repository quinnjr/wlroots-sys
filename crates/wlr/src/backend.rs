//! Backend creation and the wiring from wlroots signals to handler traits.
//!
//! This is where C calls back into Rust. Three rules govern everything below and
//! are worth stating once rather than repeating at every call site:
//!
//! 1. A `wl_listener` is linked into an intrusive list owned by the signal. The
//!    memory holding its `link` must not be freed while it is still linked, so
//!    every registration is an RAII guard ([`Registration`]) that unlinks in
//!    `Drop` — not an unlink statement at the end of a function, which the `?`
//!    on a fallible dispatch call would skip.
//! 2. The converse also bites, and wlroots documents the case that causes it:
//!    `wlr_backend_autocreate` returns a multi-backend that "will be destroyed
//!    if one of the primary underlying backends is destroyed (e.g. if the
//!    primary DRM device is unplugged)". So the whole `wlr_backend` can be freed
//!    *first*, mid-dispatch, while a `Registration` still holds a link into it —
//!    at which point unlinking is the use-after-free.
//!
//!    [`Backend::alive`] is the one fact that resolves this, and it is a field
//!    of the `Backend` rather than of any one call, because the backend dying is
//!    permanent: once it is clear, `self.raw` is dangling forever, so *every*
//!    later entry point has to refuse. `Backend` therefore watches
//!    `events.destroy` from the moment it is created — not merely while a
//!    handler loop is running, since [`crate::EventLoop::dispatch`] is public
//!    and a consumer can drive the loop (and so kill the backend) without ever
//!    calling [`Backend::run`].
//! 3. Nothing in a callback may unwind. A panic escaping an `extern "C"` fn has
//!    aborted the process since Rust 1.81, so the code reached from one avoids
//!    panicking paths where the condition is recoverable; see [`ensure_id_raw`].

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::marker::PhantomData;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;
use std::rc::Rc;

use crate::dispatch::{Dispatcher, DisplayPinGuard, Event};
use crate::id::{SourceId, attach_id, ensure_surface_id_raw, find_id, find_surface_id};
use crate::key_queue::ModifierState;
use crate::layer::Layer;
use crate::runtime::{
    CancelOutcome, GesturePhase, PointerFrame, PointerGrab, SceneObserver, TouchFrame,
    copy_nullable_string,
};
use crate::seat::{
    AxisRelativeDirection, AxisSource, KeyEvent, Modifiers, PointerAxis, SwitchType,
};
use crate::server_decoration::ServerDecorationKey;
use crate::{
    AppliedHead, Band, CommittedFields, ConstraintId, Display, Error, EventLoop, GestureId,
    Handlers, LayerSurface, LayerSurfaceId, LoopHandler, NodeId, Output, OutputHandler, OutputId,
    Popup, PopupId, PopupParent, PowerMode, Region, Result, Runtime, Surface, SurfaceId, SwitchId,
    Toplevel, ToplevelIcon, ToplevelId, TouchId, Transform, sys,
};
#[cfg(wlr_has_xwayland)]
use crate::{Box2D, XwaylandSurface, XwaylandSurfaceId};

/// `wl_seat.capability` bit values from `wayland.xml`. Not bound by
/// `wlr-sys`: `wlr_seat_set_capabilities` takes a bare `u32` (see its own
/// doc), so bindgen never had a reason to generate this enum from the
/// wlroots headers it processes, and the core `wl_seat` protocol enum is not
/// among them either. ABI-stable — it is core Wayland protocol, not
/// wlroots — and checked by `capability_bits_match_the_wayland_protocol`
/// below rather than trusted from this comment alone.
const WL_SEAT_CAPABILITY_POINTER: u32 = 1;
const WL_SEAT_CAPABILITY_KEYBOARD: u32 = 2;
/// `touch = 4` — see this constant group's own doc above. There is no
/// physical-touch-device wiring in this crate (`on_new_input` has no
/// `WLR_INPUT_DEVICE_TOUCH` arm), so this bit is only ever set through
/// [`Runtime::enable_test_touch`], not by any real device arriving.
const WL_SEAT_CAPABILITY_TOUCH: u32 = 4;

/// A wlroots backend.
///
/// Has no `Drop` *impl*, deliberately. `wlr_backend_destroy` is, in wlroots' own
/// words, "normally called automatically when the event loop is destroyed", and
/// `wlr_backend_autocreate` registers the backend with the loop for exactly
/// that. The loop belongs to the [`Display`](crate::Display), so `wl_display_destroy` in
/// `Display`'s `Drop` is what tears the backend down; calling
/// `wlr_backend_destroy` here as well would be a double free. That ordering is
/// guaranteed by the type system rather than by discipline: `'d` comes from the
/// borrowed [`EventLoop`], which itself borrows the `Display`, so a live
/// `Backend` keeps the display borrowed and `Display::drop` cannot run first.
///
/// It does have drop glue, from the destroy watch below.
pub struct Backend<'d> {
    raw: NonNull<sys::wlr_backend>,

    /// Listens on `events.destroy` for the backend's whole life, and does
    /// nothing but clear `alive` and unlink itself.
    ///
    /// Declared before `alive` because struct fields drop in declaration order
    /// and this one's `Drop` reads the flag.
    _death_watch: Registration,

    /// Whether `raw` still points at a live `wlr_backend`.
    ///
    /// Heap-allocated so the flag has an address that survives this struct being
    /// moved — `autocreate` returns a `Backend` by value, and `_death_watch`
    /// holds a raw pointer to the flag.
    ///
    /// `Rc`, not `Box`, and that is a soundness distinction rather than a
    /// stylistic one. A `Box` asserts unique ownership of its pointee, so moving
    /// the `Backend` re-tags the boxed `Cell` — which, under Stacked Borrows
    /// with `retag-fields`, pops the raw pointer `_death_watch` derived from it
    /// and makes the callback's later write model-level UB. `Rc`'s pointee is
    /// shared and carries no such assertion, so moving the handle leaves
    /// pointers into the allocation valid. `Backend` is already `!Send`/`!Sync`
    /// through its `NonNull` fields, so the non-atomic refcount costs nothing.
    ///
    /// Cleared, permanently, by [`on_owner_destroy`]. wlroots emits
    /// `events.destroy` from `wlr_backend_finish` *before* freeing anything, so
    /// the flag is always brought down while the struct is still valid — there
    /// is no window in which it reads `true` for a freed backend.
    alive: Rc<Cell<bool>>,

    /// Whether `wlr_backend_start` has already been called.
    ///
    /// Not merely bookkeeping: wlroots documents that starting a backend "may
    /// signal new_input or new_output immediately", and the headless backend
    /// does exactly that — it announces every output it already has from inside
    /// `wlr_backend_start`. Starting twice would announce them twice.
    started: Cell<bool>,

    /// The event loop this backend was created on.
    ///
    /// Kept rather than discarded so that [`Backend::run`] can dispatch the
    /// loop the backend's signals actually arrive on. Asking the caller to
    /// re-supply it as a `&Display` was the alternative, and it was
    /// unenforceable: nothing related the two, so passing a second display's
    /// loop compiled, dispatched the wrong loop, and produced silence.
    loop_: NonNull<sys::wl_event_loop>,

    _loop: PhantomData<&'d ()>,
}

/// A listener plus the context its callback needs.
///
/// `#[repr(C)]` with `listener` first so the C callback can recover this struct
/// from the `*mut wl_listener` wlroots passes it.
///
/// Deliberately *not* generic over the handler state `S`. The destroy watch is
/// created by [`Backend::autocreate`], which has no `S` to speak of, and making
/// this type generic would force a second listener type and a second
/// `Registration` to go with it. Instead `session` is type-erased and only
/// the notify function that installed it — which does know `S` — casts it back.
/// What object a [`Bound`] listener is about, if any.
///
/// One variant per tracked kind, carrying the id (or raw object pointer) the
/// callback reads back — the single field the old per-slot `Option`s folded
/// into, so a new tracked kind adds one variant here plus one `kind:` value at
/// each constructor, instead of a new field plus a `None` at every constructor
/// that does not track it.
///
/// Every payload is `Copy`, so callbacks read theirs out with
/// `let BoundKind::X(x) = (*bound).kind else { return };` — the same shape the
/// old `let Some(x) = (*bound).x else { return };` had, including the silent
/// drop when a listener fires where its kind cannot apply.
#[derive(Debug, Clone, Copy)]
enum BoundKind {
    /// A listener that routes no per-object event: the backend-level signals,
    /// the per-input-device ones, and the flag setter. Carries no identity.
    Bare,

    /// The keyboard whose key it is. The seat's may be another one.
    Keyboard(NonNull<sys::wlr_keyboard>),

    /// The surface with idle inhibitors whose signal it is, which is live then.
    IdleSurface(NonNull<sys::wlr_surface>),

    /// The output this listener belongs to, for the per-output listeners.
    ///
    /// Carried here rather than looked up from the output's addon set at
    /// callback time so that delivery cannot depend on a lookup that might
    /// miss. A miss in [`on_output_destroy`] would leave the registry holding
    /// a pointer to an output wlroots is about to free — the single failure
    /// this whole design exists to prevent.
    Output(OutputId),

    /// The toplevel this listener belongs to, for the nine per-toplevel
    /// listeners `on_new_toplevel` links plus the two per-decoration
    /// listeners `on_new_toplevel_decoration` links (keyed by the toplevel
    /// the decoration was created for, not by any id of the decoration's
    /// own — this crate mints no such id).
    ///
    /// This is what makes `on_toplevel_map`, `on_toplevel_unmap`,
    /// `on_toplevel_set_title` and `on_toplevel_destroy` sound at all:
    /// wlroots 0.20 emits `wlr_surface.events.map`/`.unmap` and
    /// `wlr_xdg_toplevel.events.set_title`/`.destroy` with a **null** `data`
    /// argument (confirmed against the C sources — `wlr_compositor.c` and
    /// `wlr_xdg_toplevel.c`), so a callback that read the id out of `data`
    /// would dereference a null pointer on the first real client. The two
    /// decoration listeners follow the identical discipline for a different
    /// reason: `on_toplevel_decoration_destroy` can fire after wlroots has
    /// already cleared `wlr_xdg_toplevel_decoration_v1::toplevel` to null
    /// (when the toplevel died first), so re-deriving the id from the
    /// decoration itself would be unsound exactly when it matters most.
    Toplevel(ToplevelId),

    /// The object of the KDE protocol this listener belongs to. That its owner
    /// is live is what a callback on one of its own signals can rely on.
    /// With what it is found by in the runtime's table.
    ServerDecoration(NonNull<sys::wlr_server_decoration>, ServerDecorationKey),

    /// The layer surface this listener belongs to, for the four per-layer-
    /// surface listeners `on_new_layer_surface` links (commit/map/unmap on
    /// the base `wlr_surface`, destroy on the layer surface's own
    /// `events.destroy`).
    ///
    /// wlroots emits `wlr_surface.events.map`/`.unmap` with a null `data`
    /// for a layer surface's base surface too — the same discipline
    /// `Toplevel`'s doc documents applies verbatim here, which is why
    /// `on_layer_surface_map`/`_unmap` read this variant rather than `data`.
    Layer(LayerSurfaceId),

    /// The scene buffer node this listener belongs to, for the six listeners
    /// [`watch_scene_buffer`] links (the buffer's five observation signals
    /// plus its node's `destroy`).
    ///
    /// The identity discipline is the same one, and matters as much: four of
    /// the five scene-buffer signals carry a *scene output* as their `data`,
    /// not the buffer, so `data` could not name the node an event is about
    /// even in principle.
    Node(NodeId),

    /// The popup this listener belongs to, for the six per-popup listeners
    /// `on_new_popup` links (commit/map/unmap on the base `wlr_surface`, the
    /// popup's own destroy/reposition, and the nested `new_popup`).
    ///
    /// Load-bearing in the same way `Toplevel` is, and one way further.
    /// wlroots emits `wlr_surface.events.map`/`.unmap` with a **null**
    /// `data`, so map/unmap could not read an id out of the signal even in
    /// principle; and whether `wlr_xdg_popup.events.{destroy,reposition}`
    /// carry a non-null `data` was not verifiable from the shipped artefacts
    /// (the emitting functions are `static`, so they are not in the export
    /// table, and the C sources are not installed). Carrying the id here
    /// makes that question stop mattering, which is the crate's standing
    /// rule anyway.
    Popup(PopupId),

    /// The generic surface this listener belongs to, for the five
    /// per-`wlr_surface` listeners `install_surface_listeners` links
    /// (commit/map/unmap/destroy/new_subsurface).
    ///
    /// Load-bearing the same way `Toplevel` is, and for the same reason:
    /// wlroots emits `wlr_surface.events.map`/`.unmap`/`.destroy` with a
    /// **null** `data`, so those callbacks recover their [`SurfaceId`] from
    /// here rather than from the signal. The two role-scoped listeners that
    /// share these surfaces (`on_new_toplevel`'s and `on_new_popup`'s) carry
    /// their own role id in their own variant; this is the generic view
    /// layered alongside them.
    Surface(SurfaceId),

    /// The Xwayland surface this listener belongs to, for the per-surface
    /// listeners `on_new_xwayland_surface` links (and the map/unmap pair
    /// `on_xwayland_surface_associate` adds on the surface once it exists).
    ///
    /// Load-bearing for the identical reason `Toplevel` is: an X11 window
    /// has no id addon (it exists before it has a `wlr_surface` to carry
    /// one), so every per-surface callback recovers its
    /// [`XwaylandSurfaceId`] from here, never from `data`.
    #[cfg(wlr_has_xwayland)]
    Xwayland(XwaylandSurfaceId),

    /// The text-input this listener belongs to, for the three per-text-input
    /// lifecycle listeners `on_new_text_input` links (`enable`/`commit`/
    /// `disable` on the text-input's own `events`).
    ///
    /// A raw object pointer rather than a minted id, because this crate mints
    /// no id for a text-input (it is keyed in `RuntimeInner::text_inputs` by
    /// its destroy listener's address). Load-bearing in the same way
    /// `Toplevel` is: wlroots 0.20 emits
    /// `wlr_text_input_v3.events.{enable,commit,disable}` with a **null**
    /// `data` argument, so a callback that read the object out of `data`
    /// would recover nothing. Set at link time by
    /// [`Registration::link_text_input`].
    TextInput(NonNull<sys::wlr_text_input_v3>),

    /// The input-method this listener belongs to, for the single per-input-
    /// method `commit` listener `on_new_input_method` links.
    ///
    /// A raw object pointer, for the reason `TextInput`'s own doc gives, and
    /// load-bearing for the identical reason: wlroots 0.20 emits
    /// `wlr_input_method_v2.events.commit` with a **null** `data`, so
    /// `on_input_method_commit` must recover the object here rather than from
    /// the signal. Set at link time by [`Registration::link_input_method`].
    InputMethod(NonNull<sys::wlr_input_method_v2>),

    /// The tablet pad this listener belongs to, for the three per-pad
    /// listeners `on_new_input` links (`button`/`ring`/`strip` on the pad's
    /// own `events`).
    ///
    /// A raw object pointer, for the reason `TextInput`'s own doc gives:
    /// `wlr_tablet_pad_{button,ring,strip}_event` carry no pad or device
    /// pointer at all — only time, button-or-position and mode — so the pad
    /// an event is about is unrecoverable from the signal and must ride
    /// along. Set at link time by [`Registration::link_tablet_pad`].
    TabletPad(NonNull<sys::wlr_tablet_pad>),

    /// The tablet tool this listener belongs to, for the per-tool destroy
    /// listener `track_tablet_tool` links.
    ///
    /// A raw object pointer, for the reason `TextInput`'s own doc gives:
    /// the tool's destroy emission carries the tool as `data` by convention,
    /// not by contract, and FIX-3 recovery must not depend on what a
    /// destroy signal happens to pass — so the handler reads the tool here
    /// instead. Set at link time by [`Registration::link_tablet_tool`].
    TabletTool(NonNull<sys::wlr_tablet_tool>),

    /// The transient seat this listener belongs to, for the per-request
    /// resource-destroy listener `on_new_transient_seat` links.
    ///
    /// A raw object pointer, for the reason `TextInput`'s own doc gives:
    /// the resource-destroy emission carries the resource, never the
    /// transient seat, and FIX-3 recovery must not depend on what a destroy
    /// signal happens to pass — so the handler reads the request here
    /// instead. Set at link time by [`Registration::link_transient_seat`].
    TransientSeat(NonNull<sys::wlr_transient_seat_v1>),

    /// The switch device this listener belongs to, for the per-switch
    /// `toggle` listener `on_new_input` links.
    ///
    /// A raw object pointer, for the reason `TabletPad`'s own doc gives: a
    /// `wlr_switch_toggle_event` carries no device pointer at all — only
    /// time, type and state — so the switch an event is about is
    /// unrecoverable from the signal and must ride along. Set at link time
    /// by [`Registration::link_switch`].
    Switch(NonNull<sys::wlr_switch>),
}

#[repr(C)]
struct Bound {
    listener: sys::wl_listener,

    /// An erased `*const Session<S>`, or null for listeners that route no
    /// events (the destroy watch). For the watch that
    /// [`Registration::link_to_owner`] adds, the listener it unlinks.
    ///
    /// The obligation this creates is the same one [`bound_of`] already carried:
    /// a notify function must be paired with the `S` its `Bound` was built for.
    /// Every site that creates one pairs the two in a single expression, so the
    /// `S` cannot drift apart from the callback:
    ///
    /// * [`Backend::autocreate`] pairs null with [`on_owner_destroy`], and
    ///   [`Registration::link_to_owner`] a listener: that callback knows no `S`.
    /// * [`Backend::run`] pairs its `*const Session<S>` with
    ///   `on_new_output::<S>`.
    /// * [`on_new_output`] — already instantiated at one `S` — forwards *its
    ///   own* `session` to `on_frame::<S>` and `on_output_destroy::<S>` at the
    ///   same `S`, so the pairing is inherited rather than re-derived.
    session: *const (),

    /// The liveness flag of whatever owns the signal this listener is linked
    /// into, or null when that owner cannot die first; see
    /// [`Registration::drop`].
    alive: *const Cell<bool>,

    /// A `Cell<bool>` the callback sets when the signal fires, or null.
    ///
    /// Separate from `alive`, which is read by [`Registration::drop`] and is
    /// about the *signal owner*'s liveness. This one is written by
    /// [`on_set_flag`] and is about the signal having fired at all — the shape
    /// `render::Renderer` needs for `events.lost`, where the object stays
    /// alive and only becomes unusable. Reusing `alive` for it would invert
    /// the meaning `Registration::drop` reads out of that field.
    flag: *const Cell<bool>,

    /// What object this listener is about, if any; [`BoundKind::Bare`] for
    /// the listeners that route no per-object event.
    ///
    /// One field rather than one `Option` slot per tracked kind, so adding a
    /// kind adds a [`BoundKind`] variant plus one value per constructor
    /// instead of a field plus a `None` at every constructor.
    kind: BoundKind,
}

// `bound_of`'s cast is sound only while `listener` is `Bound`'s first field, at
// offset 0. This fails to compile if the field order ever changes.
//
// `Bound` groups what used to be one `Option` slot per tracked kind into the
// single [`BoundKind`] `kind` field: every per-object callback reads its own
// variant (`BoundKind::Output`, `BoundKind::Toplevel`, …) with a let-else for
// the kind that cannot apply to it, and a new kind adds one variant plus one
// `kind:` value per constructor instead of a field plus a `None` at every
// constructor. The `listener`-first `#[repr(C)]` `container_of` contract above
// must keep holding regardless. The offset chain below pins the declaration
// order so a reorder fails to compile instead of silently shifting the
// `container_of` base.
const _: () = assert!(std::mem::offset_of!(Bound, listener) == 0);
const _: () = {
    assert!(std::mem::offset_of!(Bound, listener) < std::mem::offset_of!(Bound, session));
    assert!(std::mem::offset_of!(Bound, session) < std::mem::offset_of!(Bound, alive));
    assert!(std::mem::offset_of!(Bound, alive) < std::mem::offset_of!(Bound, flag));
    assert!(std::mem::offset_of!(Bound, flag) < std::mem::offset_of!(Bound, kind));
};

/// A [`Bound`] currently linked into a signal, unlinked when it drops — unless
/// the backend owning the signal died first.
///
/// The box is what keeps the listener's address stable: a `wl_list` is
/// intrusive, so the signal stores a pointer *into* this allocation and moving
/// the `Registration` (which moves only the `Box`, not its contents) must not
/// disturb it.
pub(crate) struct Registration {
    bound: Box<Bound>,
}

impl Registration {
    /// Link a fresh listener for `notify` into `signal`.
    ///
    /// # Safety
    ///
    /// * `signal` must point at an initialised `wl_signal` whose owner either
    ///   outlives the returned `Registration` or clears `alive` before freeing
    ///   itself. Passing null for `alive` asserts the former outright.
    /// * `alive`, if non-null, must outlive the returned `Registration`.
    /// * `session` must be either null, or a `*const Session<S>` for the
    ///   same `S` that `notify` casts it back to, valid for as long as the
    ///   returned `Registration` lives and satisfying `Dispatcher::emit`'s
    ///   contract for every call `notify` makes through it.
    /// * `notify` must be prepared to recover a `Bound` from the listener it is
    ///   handed, which is what [`bound_of`] does.
    // Six parameters: the signal, the callback, and the four `Bound` fields
    // this constructor exists to fill. The wrappers below are what call
    // sites actually use; collapsing the fields into a struct would only
    // move the same six values one line up, and none of them has a
    // meaningful default.
    #[allow(clippy::too_many_arguments)]
    unsafe fn link(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
        flag: *const Cell<bool>,
        kind: BoundKind,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                // `wl_signal_add` overwrites both ends via `wl_list_insert`, so
                // these nulls are never read.
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive,
            flag,
            kind,
        });

        // SAFETY: the caller guarantees `signal` is an initialised `wl_signal`,
        // and the listener is a freshly boxed one that nothing else has linked
        // anywhere. Its address stays put until this `Registration` drops,
        // which unlinks it before the box is freed.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// Link a per-Xwayland-surface listener, carrying the [`XwaylandSurfaceId`]
    /// its callback reads back from [`BoundKind::Xwayland`].
    ///
    /// A dedicated constructor rather than a parameter on [`Registration::link`]
    /// because the Xwayland variant is feature-gated — threading it through
    /// `link` would put a `#[cfg]` on every one of its call sites for a value
    /// all but these ones leave [`BoundKind::Bare`]. This builds the boxed
    /// [`Bound`] directly, exactly as `link` does, with `alive`
    /// null (the stronger claim — see [`Registration::drop`]): every one of
    /// these is dropped either from inside the surface's own destroy emission or
    /// while the run still stands.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`]: `signal` must point at an initialised
    /// `wl_signal` whose owner outlives the returned `Registration`, and
    /// `session` must be a `*const Session<S>` for the `S` `notify` casts it
    /// back to, valid for as long as the registration lives.
    #[cfg(wlr_has_xwayland)]
    unsafe fn link_xwayland(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        xwayland: XwaylandSurfaceId,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive: std::ptr::null(),
            flag: std::ptr::null(),
            kind: BoundKind::Xwayland(xwayland),
        });

        // SAFETY: as for `link` — `signal` is an initialised `wl_signal` per the
        // caller's contract, and the listener is a freshly boxed one whose
        // address stays put until this `Registration` drops.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// The address of this registration's linked `wl_listener`, as `usize`.
    ///
    /// Stable for the life of the `Registration` — the listener lives in a
    /// boxed [`Bound`] whose address `link` fixed — and equal to the `l`
    /// pointer wlroots hands the notify callback. A map keyed by this can
    /// therefore be looked up from inside the callback even on the destroy
    /// signals wlroots emits with a **null** `data` (the session lock and its
    /// surfaces both do; see `on_session_lock_surface_destroy`), where the
    /// object pointer that would otherwise be the key is unavailable.
    pub(crate) fn listener_addr(&self) -> usize {
        &self.bound.listener as *const sys::wl_listener as usize
    }

    /// Link a listener that routes no per-entity event: the backend-level
    /// signals and the per-input-device ones, which resolve their target some
    /// way other than a [`BoundKind`] variant (or route nothing at all, like
    /// the destroy watch). Fixes `kind` to [`BoundKind::Bare`] so no call
    /// site has to spell the empty identity out.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`], to which every argument is forwarded
    /// verbatim.
    pub(crate) unsafe fn link_bare(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
    ) -> Self {
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        unsafe {
            Self::link(
                signal,
                notify,
                session,
                alive,
                std::ptr::null(),
                BoundKind::Bare,
            )
        }
    }

    /// Link a listener into an external object's `destroy` signal, clearing
    /// `alive` when it fires.
    ///
    /// For an *owned* handle whose object wlroots may free on its own — an
    /// activation token expiring or being redeemed, say — where the handle must
    /// learn that its pointer has gone stale before it dereferences or frees it
    /// again. The handle stores the [`Cell<bool>`] and checks it in its own
    /// accessors and [`Drop`]; this registration is the only writer of `false`
    /// besides the handle's own destroy call.
    ///
    /// `alive` must be non-null. A null `alive` would read as "the owner
    /// outlives everything" in [`Registration::drop`], which skips the unlink —
    /// but `on_owned_object_destroy` unconditionally writes `alive` when the
    /// signal fires, so a null here would be a null dereference on exactly the
    /// destroy emission this constructor exists to observe. The debug assert
    /// below pins the contract at construction; release keeps the unconditional
    /// write the callback was written against.
    ///
    /// # Safety
    ///
    /// `signal` must point at an initialised `wl_signal`, and `alive` must be
    /// non-null and outlive the returned `Registration` (and be on the event
    /// loop's thread).
    pub(crate) unsafe fn link_owner_destroy(
        signal: *mut sys::wl_signal,
        alive: *const Cell<bool>,
    ) -> Self {
        debug_assert!(!alive.is_null(), "link_owner_destroy needs a live flag");
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        // `on_owned_object_destroy` reads only `Bound::alive`.
        unsafe { Self::link_bare(signal, on_owned_object_destroy, std::ptr::null(), alive) }
    }

    /// Link a listener that carries an arbitrary `session` pointer and an
    /// `alive` flag, for an owned object whose owner may die first and whose
    /// callback has more to do than clear the flag.
    ///
    /// The generic form of [`link_owner_destroy`](Self::link_owner_destroy):
    /// the callback recovers `session` with [`bound_session`] and must set
    /// `alive` false and unlink itself before returning (the object asserting
    /// its signal is empty afterwards is common). `Registration::drop` then
    /// reads `alive` and skips its own unlink.
    ///
    /// # Safety
    ///
    /// * `signal` must point at an initialised `wl_signal`.
    /// * `session` and `alive` must outlive the returned `Registration`.
    /// * `notify` must recover `session` with [`bound_session`], must not
    ///   unwind, and must set `*alive` false and unlink its listener.
    pub(crate) unsafe fn link_watched(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
    ) -> Self {
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        unsafe { Self::link_bare(signal, notify, session, alive) }
    }

    /// Link a listener into a signal of the backend, and with it a watch that
    /// unlinks it when the backend is destroyed. Keep both.
    ///
    /// `wlr_backend_finish` asserts that nobody listens to `new_input`,
    /// `new_output` and `destroy` any more once it has emitted `destroy`, so a
    /// listener that is only left alone afterwards aborts the process.
    ///
    /// # Safety
    ///
    /// * As for [`Registration::link`], of `signal`, `notify` and `session`.
    /// * `backend` must be live, `signal` one of its own, and `alive` its flag,
    ///   which must outlive what is returned.
    unsafe fn link_to_backend(
        backend: NonNull<sys::wlr_backend>,
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
    ) -> [Self; 2] {
        // SAFETY: forwarded.
        unsafe {
            let destroy = &raw mut (*backend.as_ptr()).events.destroy;
            Self::link_to_owner(destroy, signal, notify, session, alive)
        }
    }

    /// The same for anything else whose signals have to be empty when it has emitted
    /// `destroy`, which is on the same object as `signal`.
    ///
    /// # Safety
    ///
    /// * As for [`Registration::link`], of both signals, `notify` and `session`.
    /// * `alive` must be the flag of the object, which must outlive what is returned.
    pub(crate) unsafe fn link_to_owner(
        destroy: *mut sys::wl_signal,
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
    ) -> [Self; 2] {
        // SAFETY: forwarded. The listener stays where it is until both are
        // dropped, and the object is not destroyed between the two drops.
        unsafe {
            let mut listener = Self::link_bare(signal, notify, session, alive);
            let watch = Self::link_bare(
                destroy,
                on_owner_destroy,
                (&raw mut listener.bound.listener).cast_const().cast(),
                alive,
            );
            [watch, listener]
        }
    }

    /// Link a listener that does nothing but set `flag` when the signal fires.
    ///
    /// The shape [`crate::Renderer`] needs for `events.lost`: the renderer stays
    /// alive after a GPU reset and only becomes unusable, so there is no
    /// liveness flag to clear and no event to route — a consumer asks
    /// [`Renderer::is_lost`](crate::Renderer::is_lost) afterwards.
    ///
    /// `alive` is left null, which is the *stronger* claim (see
    /// [`Registration::drop`]): every caller of this must unlink the
    /// registration while the signal's owner is still alive.
    ///
    /// # Safety
    ///
    /// * `signal` must point at an initialised `wl_signal` whose owner outlives
    ///   the returned `Registration`.
    /// * `flag` must outlive the returned `Registration`, and must be reachable
    ///   only from the event loop's own thread.
    pub(crate) unsafe fn link_flag(signal: *mut sys::wl_signal, flag: *const Cell<bool>) -> Self {
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        // `on_set_flag` reads neither `session` nor `kind`.
        unsafe {
            Self::link(
                signal,
                on_set_flag,
                std::ptr::null(),
                std::ptr::null(),
                flag,
                BoundKind::Bare,
            )
        }
    }

    /// Link a per-output listener, carrying the [`OutputId`] its callback reads
    /// back from [`BoundKind::Output`].
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`], to which the shared arguments are
    /// forwarded verbatim.
    unsafe fn link_output(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
        id: OutputId,
    ) -> Self {
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        unsafe {
            Self::link(
                signal,
                notify,
                session,
                alive,
                std::ptr::null(),
                BoundKind::Output(id),
            )
        }
    }

    /// Link a per-toplevel (or per-decoration) listener, carrying the
    /// [`ToplevelId`] its callback reads back from [`BoundKind::Toplevel`].
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`], to which the shared arguments are
    /// forwarded verbatim.
    unsafe fn link_toplevel(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
        toplevel: ToplevelId,
    ) -> Self {
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        unsafe {
            Self::link(
                signal,
                notify,
                session,
                alive,
                std::ptr::null(),
                BoundKind::Toplevel(toplevel),
            )
        }
    }

    /// Link a listener on an object of the KDE protocol. `alive` is null, so it
    /// has to be unlinked while the object is live.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`], to which the shared arguments are
    /// forwarded verbatim.
    unsafe fn link_server_decoration(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        decoration: NonNull<sys::wlr_server_decoration>,
        key: ServerDecorationKey,
    ) -> Self {
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        unsafe {
            Self::link(
                signal,
                notify,
                session,
                std::ptr::null(),
                std::ptr::null(),
                BoundKind::ServerDecoration(decoration, key),
            )
        }
    }

    /// Link a per-layer-surface listener, carrying the [`LayerSurfaceId`] its
    /// callback reads back from [`BoundKind::Layer`].
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`], to which the shared arguments are
    /// forwarded verbatim.
    unsafe fn link_layer(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
        layer: LayerSurfaceId,
    ) -> Self {
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        unsafe {
            Self::link(
                signal,
                notify,
                session,
                alive,
                std::ptr::null(),
                BoundKind::Layer(layer),
            )
        }
    }

    /// Link a per-scene-buffer listener, carrying the [`NodeId`] its callback
    /// reads back from [`BoundKind::Node`].
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`], to which the shared arguments are
    /// forwarded verbatim.
    unsafe fn link_node(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        node: NodeId,
    ) -> Self {
        // SAFETY: forwarded verbatim; the caller upholds `link`'s contract.
        // `alive` is null, which is the *stronger* claim (see
        // [`Registration::drop`]): every one of these registrations is dropped
        // either from inside the node's own destroy emission
        // (`on_scene_buffer_node_destroy`) or while the run — and so the scene
        // — is still standing.
        unsafe {
            Self::link(
                signal,
                notify,
                session,
                std::ptr::null(),
                std::ptr::null(),
                BoundKind::Node(node),
            )
        }
    }

    /// Link a per-popup listener, carrying the [`PopupId`] its callback reads
    /// back from [`BoundKind::Popup`].
    ///
    /// A dedicated constructor rather than a parameter on
    /// [`Registration::link`], following `link_xwayland`'s precedent: `link`
    /// only carries the kinds its own call sites use, and threading every
    /// kind through it would burden each call site with a value all but these
    /// leave [`BoundKind::Bare`]. This builds the boxed [`Bound`] directly,
    /// exactly as `link` does.
    ///
    /// `alive` is null, which is the **stronger** claim (see
    /// [`Registration::drop`]): every one of these is dropped from inside the
    /// popup's own destroy emission, while the popup is still alive, or while
    /// the run — and so the whole session table — still stands.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`]: `signal` must point at an initialised
    /// `wl_signal` whose owner outlives the returned `Registration`, and
    /// `session` must be a `*const Session<S>` for the `S` `notify` casts it
    /// back to, valid for as long as the registration lives.
    unsafe fn link_popup(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        popup: PopupId,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive: std::ptr::null(),
            flag: std::ptr::null(),
            kind: BoundKind::Popup(popup),
        });

        // SAFETY: as for `link` — `signal` is an initialised `wl_signal` per the
        // caller's contract, and the listener is a freshly boxed one whose
        // address stays put until this `Registration` drops.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// Link a per-`wlr_surface` generic listener, carrying the [`SurfaceId`]
    /// its callback reads back from [`BoundKind::Surface`].
    ///
    /// A dedicated constructor rather than a parameter on
    /// [`Registration::link`], following `link_popup`'s precedent: `link`
    /// only carries the kinds its own call sites use. This builds the boxed
    /// [`Bound`] directly, exactly as `link` does.
    ///
    /// `alive` is null, which is the **stronger** claim (see
    /// [`Registration::drop`]): every one of these is dropped from inside the
    /// surface's own destroy emission, while the surface is still alive, or
    /// while the run — and so the whole session table — still stands.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`]: `signal` must point at an initialised
    /// `wl_signal` whose owner outlives the returned `Registration`, and
    /// `session` must be a `*const Session<S>` for the `S` `notify` casts it
    /// back to, valid for as long as the registration lives.
    unsafe fn link_surface(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        surface: SurfaceId,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive: std::ptr::null(),
            flag: std::ptr::null(),
            kind: BoundKind::Surface(surface),
        });

        // SAFETY: as for `link` — `signal` is an initialised `wl_signal` per the
        // caller's contract, and the listener is a freshly boxed one whose
        // address stays put until this `Registration` drops.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// Link a per-text-input lifecycle listener, carrying the raw
    /// `wlr_text_input_v3` its callback reads back from
    /// [`BoundKind::TextInput`].
    ///
    /// A dedicated constructor rather than a parameter on
    /// [`Registration::link`], following `link_popup`'s precedent: `link`
    /// only carries the kinds its own call sites use. This builds the boxed
    /// [`Bound`] directly, exactly as `link` does.
    ///
    /// Load-bearing because wlroots 0.20 emits
    /// `wlr_text_input_v3.events.{enable,commit,disable}` with a **null**
    /// `data` (see [`BoundKind::TextInput`]); the recovered object is what
    /// `on_text_input_enable`/`_commit`/`_disable` act on.
    ///
    /// `alive` is null — the **stronger** claim (see [`Registration::drop`]):
    /// every one of these is dropped from inside the text-input's own destroy
    /// emission, while the text-input is still alive, or while the run still
    /// stands.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`]: `signal` must point at an initialised
    /// `wl_signal` whose owner outlives the returned `Registration`, and
    /// `session` must be a `*const Session<S>` for the `S` `notify` casts it
    /// back to, valid for as long as the registration lives.
    unsafe fn link_text_input(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        text_input: NonNull<sys::wlr_text_input_v3>,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive: std::ptr::null(),
            flag: std::ptr::null(),
            kind: BoundKind::TextInput(text_input),
        });

        // SAFETY: as for `link` — `signal` is an initialised `wl_signal` per the
        // caller's contract, and the listener is a freshly boxed one whose
        // address stays put until this `Registration` drops.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// Link the per-input-method `commit` listener, carrying the raw
    /// `wlr_input_method_v2` its callback reads back from
    /// [`BoundKind::InputMethod`].
    ///
    /// A dedicated constructor for the same reason `link_text_input` is, and
    /// load-bearing for the same reason: wlroots 0.20 emits
    /// `wlr_input_method_v2.events.commit` with a **null** `data` (see
    /// [`BoundKind::InputMethod`]); the recovered object is what
    /// `on_input_method_commit` reads its committed `current` state from.
    ///
    /// `alive` is null — the **stronger** claim (see [`Registration::drop`]):
    /// this is dropped from inside the input-method's own destroy emission, or
    /// while the run still stands.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`]: `signal` must point at an initialised
    /// `wl_signal` whose owner outlives the returned `Registration`, and
    /// `session` must be a `*const Session<S>` for the `S` `notify` casts it
    /// back to, valid for as long as the registration lives.
    unsafe fn link_input_method(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        input_method: NonNull<sys::wlr_input_method_v2>,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive: std::ptr::null(),
            flag: std::ptr::null(),
            kind: BoundKind::InputMethod(input_method),
        });

        // SAFETY: as for `link` — `signal` is an initialised `wl_signal` per the
        // caller's contract, and the listener is a freshly boxed one whose
        // address stays put until this `Registration` drops.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// Link a per-tablet-pad listener, carrying the raw `wlr_tablet_pad` its
    /// callback reads back from [`BoundKind::TabletPad`].
    ///
    /// A dedicated constructor for the same reason `link_text_input` is, and
    /// load-bearing for the same reason: the pad button/ring/strip events
    /// name no pad (see [`BoundKind::TabletPad`]).
    ///
    /// Unlike `link_input_method`, `alive` is the owning device's liveness
    /// flag, not null: these listeners live in the device's
    /// [`InputDevice`] entry, and the pad (which *is* the device) can die
    /// first — `on_input_destroy` drops the entry, and `Drop` consults this
    /// flag before unlinking.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`]: `signal` must point at an initialised
    /// `wl_signal` on the given pad, `session` must be a `*const Session<S>`
    /// for the `S` `notify` casts it back to, and `alive` must outlive the
    /// returned `Registration`.
    unsafe fn link_tablet_pad(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
        tablet_pad: NonNull<sys::wlr_tablet_pad>,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive,
            flag: std::ptr::null(),
            kind: BoundKind::TabletPad(tablet_pad),
        });

        // SAFETY: as for `link` — `signal` is an initialised `wl_signal` per
        // the caller's contract, and the listener is a freshly boxed one
        // whose address stays put until this `Registration` drops.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// Link a per-tablet-tool destroy listener, carrying the raw
    /// `wlr_tablet_tool` its callback reads back from
    /// [`BoundKind::TabletTool`].
    ///
    /// A dedicated constructor for the same reason `link_tablet_pad` is,
    /// and load-bearing for the same reason: per-tool identity must not
    /// depend on the destroy signal's `data` (see [`BoundKind::TabletTool`]).
    ///
    /// `alive` is null — the **stronger** claim (see [`Registration::drop`]):
    /// this is dropped from inside the tool's own destroy emission, from
    /// `on_input_destroy`'s device sweep while the emission the tools die
    /// in is still running, or while the run still stands — the same three
    /// exits `link_input_method` documents, and sound for the same reason:
    /// wlroots frees a tool only after emitting on it (or on its device),
    /// so reaching `Drop` at all proves a live owner, exactly as for the
    /// keyboard/pointer listeners `on_input_destroy` drops in the same
    /// emission.
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`]: `signal` must point at the given
    /// tool's initialised `events.destroy`, `session` must be a
    /// `*const Session<S>` for the `S` `notify` casts it back to, valid for
    /// as long as the registration lives.
    unsafe fn link_tablet_tool(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        tablet_tool: NonNull<sys::wlr_tablet_tool>,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive: std::ptr::null(),
            flag: std::ptr::null(),
            kind: BoundKind::TabletTool(tablet_tool),
        });

        // SAFETY: as for `link` — `signal` is an initialised `wl_signal` per
        // the caller's contract, and the listener is a freshly boxed one
        // whose address stays put until this `Registration` drops.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// Link a per-switch `toggle` listener, carrying the raw `wlr_switch`
    /// its callback reads back from [`BoundKind::Switch`].
    ///
    /// A dedicated constructor for the same reason `link_tablet_pad` is,
    /// and load-bearing for the same reason: per-switch identity must not
    /// depend on the toggle signal's `data` — which is the toggle event,
    /// naming no device at all — so the handler reads the switch here
    /// instead (see [`BoundKind::Switch`]).
    ///
    /// # Safety
    ///
    /// As for [`Registration::link`]: `signal` must point at the given
    /// switch's initialised `events.toggle`, `session` must be a
    /// `*const Session<S>` for the `S` `notify` casts it back to, valid for
    /// as long as the registration lives.
    unsafe fn link_switch(
        signal: *mut sys::wl_signal,
        notify: sys::wl_notify_func_t,
        session: *const (),
        alive: *const Cell<bool>,
        switch: NonNull<sys::wlr_switch>,
    ) -> Self {
        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify,
            },
            session,
            alive,
            flag: std::ptr::null(),
            kind: BoundKind::Switch(switch),
        });

        // SAFETY: as for `link` — `signal` is an initialised `wl_signal` per
        // the caller's contract, and the listener is a freshly boxed one
        // whose address stays put until this `Registration` drops.
        unsafe { sys::wl_signal_add(signal, &raw mut bound.listener) };

        Registration { bound }
    }

    /// Link a per-request resource-destroy listener, carrying the raw
    /// `wlr_transient_seat_v1` its callback reads back from
    /// [`BoundKind::TransientSeat`].
    ///
    /// A dedicated constructor for the same reason `link_tablet_tool` is,
    /// and load-bearing for the same reason: the resource-destroy emission
    /// carries the resource, never the request, so per-request identity
    /// must not depend on the signal's `data` (see
    /// [`BoundKind::TransientSeat`]).
    ///
    /// Unlike every other constructor here this links through libwayland,
    /// not wlroots: a client resource exposes no `wl_signal` field to link
    /// into (its destroy list is private to libwayland), so this reaches
    /// `wl_resource_add_destroy_listener` through `ffi_dispatch!` exactly
    /// as `on_new_text_input` reaches `wl_resource_get_client`.
    ///
    /// `alive` is null — the **stronger** claim (see [`Registration::drop`]):
    /// libwayland emits the destroy listeners before it frees the resource,
    /// and this one drops itself from there, so reaching `Drop` at all proves
    /// a live owner.
    ///
    /// It belongs to the request's entry in the runtime, not to a run: the
    /// entry may be answered after the run that recorded it, and the event
    /// loop can free the request in between.
    ///
    /// # Safety
    ///
    /// `resource` must be a live `wl_resource`, and `runtime` must outlive the
    /// registration.
    pub(crate) unsafe fn link_transient_seat(
        resource: NonNull<sys::wl_resource>,
        runtime: *const crate::runtime::RuntimeInner,
        transient_seat: NonNull<sys::wlr_transient_seat_v1>,
    ) -> Self {
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        let mut bound = Box::new(Bound {
            listener: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify: on_transient_seat_resource_destroy,
            },
            session: runtime.cast::<()>(),
            alive: std::ptr::null(),
            flag: std::ptr::null(),
            kind: BoundKind::TransientSeat(transient_seat),
        });

        // SAFETY: `resource` is live per the caller's contract, and the
        // listener is a freshly boxed one whose address stays put until
        // this `Registration` drops — which unlinks it before the box is
        // freed, exactly as for `link`.
        unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_add_destroy_listener,
                resource.as_ptr(),
                &raw mut bound.listener
            )
        };

        Registration { bound }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // A null flag means the signal's owner cannot predecease this
        // registration, so there is nothing to consult. That is how the
        // per-output listeners are registered, and it is a stronger claim than
        // the flag rather than a weaker one: wlroots emits an output's
        // `events.destroy` *before* it frees the output, and
        // [`on_output_destroy`] drops these two registrations from inside that
        // emission — so a per-output registration reaching this point at all
        // proves its output is still alive. Reusing the *backend*'s flag here
        // would be actively wrong: the multi-backend emits its own destroy
        // before tearing its sub-backends (and so their outputs) down, so the
        // flag can already read false while the output is very much alive and
        // still needs unlinking from.
        let owner_alive = self.bound.alive.is_null() || {
            // SAFETY: `link` required a non-null `alive` to outlive this
            // `Registration`, so it is live here. Only a shared read of a
            // `Cell<bool>`, and every access to it is on the event loop's
            // single thread.
            unsafe { (*self.bound.alive).get() }
        };

        if !owner_alive {
            // The backend owning the signal was destroyed while this listener
            // was linked into it, so the neighbours this listener names are
            // freed and there is nothing valid to unlink from. Dropping the box
            // without unlinking is correct *and* complete: the list head died
            // with its owner, so nothing can walk back into this allocation.
            return;
        }

        // SAFETY: `link` put this listener into a signal's list and nothing
        // else ever unlinks it, so it is still linked; and the flag checked
        // above says the backend that owns the signal is still alive, so the
        // neighbours `wl_list_remove` writes through are valid. This runs
        // before the box is freed, which is the whole reason the unlink lives
        // in `Drop` rather than at the end of `run`: an early `?` return there
        // would free a still-linked listener.
        unsafe { remove_listener(&raw mut self.bound.listener) };
    }
}

/// The liveness gate every entry point that touches `raw` passes through.
///
/// A free function rather than a method so it is unit-testable without a real
/// backend — constructing a [`Backend`] needs wlroots and a display, which
/// would put the one branch that decides whether a dangling pointer gets
/// dereferenced beyond the reach of a cheap test.
fn alive_or_err(alive: &Cell<bool>) -> Result<()> {
    if alive.get() {
        Ok(())
    } else {
        Err(Error::Destroyed("wlr_backend"))
    }
}

/// Everything one [`Backend::run`] call owns and its callbacks reach.
///
/// The registry is the point of it. A deferred [`Event`] carries an
/// [`OutputId`] rather than a pointer, because the object may be destroyed
/// between queueing and delivery — so delivery has to turn the id back into a
/// pointer, and that is only sound if a destroyed output cannot still be found
/// here. [`on_output_destroy`] removes the entry synchronously, from inside the
/// emission wlroots performs *before* freeing the output, so a lookup after
/// destruction misses and the event is dropped.
///
/// Owned by `run` rather than by the [`Backend`], and that is forced rather than
/// chosen: the per-output listeners in an entry must call handlers on `S`, and
/// `S` is chosen per `run` call. A registry outliving the call would outlive the
/// `Dispatcher<S>` and the `&mut S` its listeners name, and any output signal
/// firing afterwards — a consumer driving [`crate::EventLoop::dispatch`]
/// themselves is enough — would dereference both. A process-wide or
/// thread-local registry has the same defect and adds another: two backends, or
/// two successive `run` calls, would share one table and hand out each other's
/// outputs.
///
/// The visible cost is that outputs announced during one `run` are not
/// re-announced by the next one; wlroots offers no way to enumerate a backend's
/// existing outputs, so there is nothing to replay from.
struct Session<'r, S> {
    dispatcher: Dispatcher<S>,
    outputs: RefCell<HashMap<OutputId, OutputEntry>>,

    /// This run's listeners on every live toplevel: the id addon is what
    /// resolves an event back to a [`ToplevelId`], and these are what keep
    /// the callbacks that read it linked. Removed, and so unlinked, from
    /// `on_toplevel_destroy` — before the toplevel is freed, mirroring
    /// `outputs` above.
    toplevels: RefCell<HashMap<ToplevelId, ToplevelListeners>>,

    /// This run's listeners on every live decoration object, keyed by the
    /// toplevel it belongs to. Removed, and so unlinked, from
    /// `on_toplevel_decoration_destroy` when the decoration dies, and from
    /// `on_toplevel_destroy` when its toplevel dies first — mirroring
    /// `toplevels`' own destroy-triggered removal, but from two independent
    /// sites instead of one; see `RuntimeInner::decorations`'s own doc for
    /// why both exist.
    decorations: RefCell<HashMap<ToplevelId, DecorationListeners>>,

    /// This run's listeners on every live object of the KDE protocol. Removed,
    /// and so unlinked, from `on_server_decoration_destroy`, before the object
    /// is freed.
    server_decorations:
        RefCell<HashMap<NonNull<sys::wlr_server_decoration>, ServerDecorationListeners>>,

    /// This run's listeners on every live layer surface. Removed, and so
    /// unlinked, from `on_layer_surface_destroy` — before the layer surface
    /// is freed, mirroring `toplevels` above.
    layers: RefCell<HashMap<LayerSurfaceId, LayerSurfaceListeners>>,

    /// This run's listeners on every live popup. Removed, and so unlinked, from
    /// `on_popup_destroy` — before the popup is freed, mirroring `toplevels`
    /// and `layers` above.
    popups: RefCell<HashMap<PopupId, PopupListeners>>,

    /// This run's five generic listeners on every live `wlr_surface` it has
    /// minted a [`SurfaceId`] for: the surface's commit/map/unmap/destroy and
    /// its `new_subsurface`. Removed, and so unlinked, from
    /// `on_surface_destroy_generic` (and from the xwayland dissociate path)
    /// before the surface is freed, mirroring `toplevels` above.
    surfaces: RefCell<HashMap<SurfaceId, SurfaceListeners>>,

    /// This run's listeners on every live input device, one [`InputDevice`]
    /// per device, keyed by the device's own `*mut wlr_input_device` address
    /// (as `usize`) — unlike the destroy-only removal `outputs` and
    /// `toplevels` do at the *end* of a run, `on_input_destroy` must find
    /// and remove one specific device's entry synchronously, mid-run, the
    /// moment that device is unplugged (see [`InputDevice`]'s own doc for
    /// why), and the device pointer is exactly the key
    /// `wlr_input_device_finish` hands that callback.
    inputs: RefCell<HashMap<usize, InputDevice>>,

    /// This run's destroy listener on every drag icon currently visible,
    /// keyed by the drag icon's own `*mut wlr_drag_icon` address (as
    /// `usize`) — mirrors `inputs`' keying discipline exactly, and for the
    /// same reason: `on_start_drag`'s destroy listener must find and remove
    /// one specific icon's entry synchronously, the moment that icon is
    /// destroyed, so it can clear [`RuntimeInner::drag_icon_tree`] before
    /// wlroots frees the scene tree stored there. Keyed by the *icon*, not
    /// the drag: wlroots frees the tree from two independent paths — the
    /// drag ending normally, and a client destroying the drag-icon surface
    /// mid-drag while the drag itself survives — and `(*icon).events.destroy`
    /// is the one signal both paths fire, always in the same synchronous
    /// emission that frees the tree; `(*drag).events.destroy` does not fire
    /// on the second path at all. A drag with no icon never gets an entry
    /// here — `on_start_drag` returns before linking anything when
    /// `(*drag).icon` is null.
    drags: RefCell<HashMap<usize, Registration>>,

    /// This run's listeners on every scene buffer node a consumer asked to
    /// observe, keyed by that node's [`NodeId`].
    ///
    /// Unlike every other table here these are opt-in:
    /// [`Runtime::observe_scene_buffer`](crate::Runtime::observe_scene_buffer)
    /// is what fills a row, reaching this table through the erased hook
    /// `install_scene_observer` plants on the runtime for the life of the run.
    /// A row is removed — and so unlinked — either by
    /// [`Runtime::unobserve_scene_buffer`](crate::Runtime::unobserve_scene_buffer),
    /// or by `on_scene_buffer_node_destroy` from inside the node's own destroy
    /// emission, before wlroots frees the signals these are linked into.
    scene_buffers: RefCell<HashMap<NodeId, SceneBufferListeners>>,

    /// This run's destroy listener on every shortcuts inhibitor currently
    /// live, keyed by the `destroy` listener's own address (as `usize`) —
    /// same discipline as `idle_inhibitors` (wlroots emits with surface as
    /// `data`). The active flag is tracked in the runtime map.
    shortcuts_inhibitors: RefCell<HashMap<usize, Registration>>,

    /// This run's destroy listener on every tracked hardware tablet tool,
    /// keyed by the tool's own address (recovered from the bound slot, not
    /// from the signal data). Removed, and so unlinked, from
    /// `on_tablet_tool_destroy` — and swept for a whole tablet by
    /// `on_input_destroy` — before wlroots frees the tool, mirroring
    /// `shortcuts_inhibitors` above.
    tablet_tools: RefCell<HashMap<usize, Registration>>,

    /// This run's `new_surface`/`unlock`/`destroy` listeners on every live
    /// `wlr_session_lock_v1`, keyed by the `destroy` listener's own address
    /// (as `usize`) — NOT the lock object's, because wlroots emits the
    /// session-lock `destroy` signal with a null `data`, so the handler
    /// recovers its key from the firing `wl_listener` `l` instead.
    /// `on_session_lock_destroy` must find and remove one specific
    /// lock's listeners synchronously the moment that lock is destroyed, so
    /// the three-listener bundle is dropped (and unlinked) together. At most
    /// one entry is normally live — wlroots serialises locks — but the map,
    /// not a single slot, is what lets a lock's destroy remove exactly its own
    /// bundle by key without assuming which one it is.
    session_locks: RefCell<HashMap<usize, SessionLockListeners>>,

    /// This run's `commit`/`destroy` listeners on every live
    /// `wlr_session_lock_surface_v1`, keyed by the `destroy` listener's own
    /// address (as `usize`) — NOT the lock-surface object's, because wlroots
    /// emits the `destroy` signal with a null `data`; the handler recovers its
    /// key from the firing `wl_listener`. The commit listener
    /// has the pointer enter what is under it; the
    /// surface's scene tree has a watch of the runtime's own. Removed — and so
    /// unlinked — from
    /// `on_session_lock_surface_destroy`, mirroring `drags`.
    lock_surfaces: RefCell<HashMap<usize, LockSurfaceListeners>>,

    /// This run's `set_region`/`destroy` listeners on every live
    /// `wlr_pointer_constraint_v1`, keyed by the `destroy` listener's own
    /// address (as `usize`). wlroots does emit the constraint's `destroy`
    /// signal with the constraint itself as `data` (unlike the null-`data`
    /// session-lock/lock-surface signals and the surface-`data` idle-inhibitor
    /// one), but this map keys on the firing listener regardless — the same
    /// discipline every other destroy-keyed table here uses, so identity never
    /// depends on what a given signal happens to pass. `on_pointer_constraint_destroy`
    /// removes one specific constraint's entry synchronously the moment that
    /// constraint is destroyed, dropping the two-listener bundle (and unlinking
    /// it) together, and clears [`RuntimeInner::active_constraint`] if the
    /// entry it removed was the active one.
    pointer_constraints: RefCell<HashMap<usize, PointerConstraintListeners>>,

    /// This run's per-surface listeners on every live `wlr_xwayland_surface`,
    /// keyed by [`XwaylandSurfaceId`] — unlike the destroy-addr-keyed tables
    /// above, an X11 window carries a real crate-minted id (see
    /// [`BoundKind::Xwayland`]), so it is keyed the way `toplevels` is. Removed —
    /// and so unlinked — from `on_xwayland_surface_destroy` before wlroots frees
    /// the surface, and cleared wholesale by [`XwaylandSurfaceTableGuard`] when
    /// the run returns, the same "an id is only good for the call that announced
    /// it" rule every other by-id table here follows.
    #[cfg(wlr_has_xwayland)]
    xwayland_surfaces: RefCell<HashMap<XwaylandSurfaceId, XwaylandSurfaceListeners>>,

    /// Owned [`AppliedHead`] payloads awaiting delivery to
    /// [`OutputHandler::output_configuration_applied`], one `Vec` per
    /// successful `zwlr_output_manager_v1` apply. The matching
    /// [`Event::OutputConfigurationApplied`] marker carries no data — it cannot,
    /// being `Copy`/`Eq` — so the payload is staged here and popped, FIFO, when
    /// the marker is delivered. `on_output_manager_apply` pushes exactly one
    /// payload immediately before emitting exactly one marker, so the two
    /// queues stay in lock-step (see that handler, and the marker's own doc).
    applied_heads: RefCell<VecDeque<Vec<AppliedHead>>>,

    /// The runtime this run is serving, borrowed for the call.
    ///
    /// Borrowed rather than cloned so that `Session`'s lifetime, and the
    /// registrations it owns, cannot outlive the `&Runtime` the caller passed
    /// — the same argument that keeps the registry itself run-local.
    runtime: &'r Runtime,

    /// How this run routes an [`Event`]. Stored rather than chosen at the
    /// callback, because `run` and `run_all` route differently and the
    /// callbacks are shared.
    deliver: fn(&Session<'r, S>, &mut S, Event),
}

/// One live output, and this session's listeners on it.
///
/// Field order is load-bearing in the same way [`Backend`]'s is: the two
/// registrations must drop — and so unlink from the output's signals — as part
/// of removing the entry, which happens while the output is still alive.
struct OutputEntry {
    raw: *mut sys::wlr_output,
    _frame: Registration,
    _destroy: Registration,
    _commit: Registration,
    _damage: Registration,
    _precommit: Registration,
    _bind: Registration,
    _request_state: Registration,
    /// Damage snapshots accumulated since the last delivery, unioned on
    /// every emission so coalesced deliveries still repaint everything.
    /// Taken (not borrowed) at delivery, because the handler runs arbitrary
    /// code that can re-enter and emit more damage. Read and written only
    /// through [`accumulate_damage`] / [`take_pending_damage`] below, which
    /// own the union-not-replace rule and the skip-on-empty rule.
    pending_damage: RefCell<Option<Region>>,
}

/// Union `snapshot` into the slot, replacing nothing: the newest region
/// joins the accumulated set rather than evicting it. Pure (no registry,
/// no C frame), so this is the unit under test — [`accumulate_damage`]
/// adds only the borrow dance around it.
fn union_into(slot: &mut Option<Region>, snapshot: Region) {
    *slot = Some(match slot.take() {
        Some(prev) => prev.union(&snapshot),
        None => snapshot,
    });
}

/// Union `snapshot` into the output's pending damage, for emission sites.
///
/// Returns whether the snapshot landed. The two `false` meanings are
/// deliberately distinguishable below: an empty snapshot is expected (silent
/// by design — wlroots emits damage on every commit even when nothing is
/// staged), while contention or an unknown id is unexpected (a `debug_assert`
/// fires, and the caller still drops the emit since delivery would find an
/// empty-or-stale slot and silently lose the newest region).
fn accumulate_damage<S>(session: &Session<'_, S>, id: OutputId, snapshot: Region) -> bool {
    if snapshot.is_empty() {
        // Nothing to repaint: wlroots emits the damage signal on every
        // commit even when the staged damage is empty, and delivering those
        // would wake the compositor for no-op regions. Expected, so silent by
        // design — unlike the contention and unknown-id arms below, which
        // should never fire.
        return false;
    }
    let Ok(entries) = session.outputs.try_borrow_mut() else {
        debug_assert!(false, "damage emitted under a registry borrow");
        return false;
    };
    let Some(entry) = entries.get(&id) else {
        // The id came from a live listener's `Bound`, whose entry is removed
        // only in the output's own destroy emission — after which the
        // listener is unlinked and no damage can fire. Unexpected, so
        // asserted like the contention arms; still dropped, never trapped.
        debug_assert!(false, "damage for an output the registry has forgotten");
        return false;
    };
    let Ok(mut slot) = entry.pending_damage.try_borrow_mut() else {
        debug_assert!(false, "damage emitted while the slot is borrowed");
        return false;
    };
    union_into(&mut slot, snapshot);
    true
}

/// Take the output's pending damage for delivery, leaving the slot empty.
/// `None` means nothing survived to delivery — skip the handler call rather
/// than inventing damage. Shared by `deliver` and `deliver_all` so the
/// take-not-borrow rule has one home.
fn take_pending_damage<S>(session: &Session<'_, S>, id: OutputId) -> Option<Region> {
    session
        .outputs
        .try_borrow()
        .ok()?
        .get(&id)?
        .pending_damage
        .take()
}

/// One live toplevel's listeners: the surface's commit/map/unmap, the
/// toplevel's own set_title/destroy, its client-request signals, and the `new_popup` that announces a
/// popup created on it. Field order is not load-bearing here —
/// unlike [`OutputEntry`], nothing here owns the `Bound` any of the others
/// recover their session from — but all must drop, and so unlink, as
/// part of removing the entry, which happens while the toplevel is still
/// alive.
struct ToplevelListeners {
    _commit: Registration,
    _map: Registration,
    _unmap: Registration,
    _set_title: Registration,
    _destroy: Registration,
    _request_maximize: Registration,
    _request_fullscreen: Registration,
    _request_minimize: Registration,
    _request_move: Registration,
    _request_resize: Registration,
    _request_show_window_menu: Registration,
    _new_popup: Registration,
}

/// One observed scene buffer node's listeners: the buffer's five observation
/// signals, and its node's `destroy`.
///
/// Field order is not load-bearing, as for [`ToplevelListeners`], but all six
/// must drop — and so unlink — as part of removing the entry, which happens
/// while the node is still alive.
struct SceneBufferListeners {
    _outputs_update: Registration,
    _output_enter: Registration,
    _output_leave: Registration,
    _output_sample: Registration,
    _frame_done: Registration,
    _destroy: Registration,
}

/// One live decoration object's two listeners: its own `request_mode` and
/// `destroy`. Field order is not load-bearing, as for `ToplevelListeners`.
struct DecorationListeners {
    _request_mode: Registration,
    _destroy: Registration,
}

/// The listeners on one live object of the KDE protocol.
struct ServerDecorationListeners {
    _mode: Registration,
    _destroy: Registration,
}

/// One live layer surface's listeners: the base surface's commit/map/unmap,
/// the layer surface's own `destroy`, and the `new_popup` that announces a
/// popup created on it. Field order is not load-bearing, as for
/// [`ToplevelListeners`]; all five must drop, and so unlink, as part of
/// removing the entry.
struct LayerSurfaceListeners {
    _commit: Registration,
    _map: Registration,
    _unmap: Registration,
    _destroy: Registration,
    _new_popup: Registration,
}

/// One live popup's listeners: the base surface's commit/map/unmap, the popup's
/// own destroy and reposition, and the `new_popup` that catches a nested child.
/// Field order is not load-bearing, as for [`ToplevelListeners`], but all six
/// must drop — and so unlink — as part of removing the entry, which happens from
/// inside the popup's own destroy emission, while it is still alive.
struct PopupListeners {
    _commit: Registration,
    _map: Registration,
    _unmap: Registration,
    _destroy: Registration,
    _reposition: Registration,
    _new_popup: Registration,
}

/// One live generic `wlr_surface`'s five listeners: the surface's
/// `commit`/`map`/`unmap`/`destroy`, plus the `new_subsurface` that announces
/// a child. Field order is not load-bearing, as for [`ToplevelListeners`], but
/// all five must drop — and so unlink — as part of removing the entry, which
/// happens from inside the surface's own destroy emission, while the surface
/// is still alive.
///
/// These are linked in addition to whatever role-scoped listeners the surface
/// already carries (`on_new_toplevel`'s, `on_new_popup`'s, …): wlroots lets a
/// `wl_signal` hold as many listeners as it likes, and each reads its own
/// [`BoundKind`] out of its own [`Bound`].
struct SurfaceListeners {
    _commit: Registration,
    _map: Registration,
    _unmap: Registration,
    _destroy: Registration,
    _new_subsurface: Registration,
}

/// One live `wlr_session_lock_v1`'s three listeners: `new_surface`, `unlock`,
/// and the lock's own `destroy`. Field order is not load-bearing, as for
/// [`ToplevelListeners`] — all three must drop, and so unlink, as part of
/// removing the entry, which happens while the lock is still alive (its own
/// `destroy` emission removes it, after `wl_signal_emit_mutable` has already
/// advanced past the firing listener).
struct SessionLockListeners {
    _new_surface: Registration,
    _unlock: Registration,
    _destroy: Registration,
}

/// One live `wlr_session_lock_surface_v1`'s listeners: the base surface's
/// `commit` (upon which the pointer may enter it) and the lock surface's
/// own `destroy`. Field order is not load-bearing, as for [`ToplevelListeners`].
/// One live `wlr_pointer_constraint_v1`'s listeners: its own `set_region` and
/// `destroy`. Field order is not load-bearing, as for [`ToplevelListeners`] —
/// both must drop, and so unlink, as part of removing the entry, which happens
/// while the constraint is still alive (its own `destroy` emission removes it,
/// after `wl_signal_emit_mutable` has advanced past the firing listener).
struct PointerConstraintListeners {
    _set_region: Registration,
    _destroy: Registration,
    /// The constraint this entry's listeners are linked on, as a raw pointer,
    /// so `on_pointer_constraint_destroy` can tell whether the constraint it is
    /// tearing down is the one recorded in
    /// [`RuntimeInner::active_constraint`](crate::runtime::RuntimeInner) and
    /// clear it. Captured at link time rather than read from the destroy
    /// signal's `data`, keeping identity independent of the signal.
    constraint: NonNull<sys::wlr_pointer_constraint_v1>,
}

struct LockSurfaceListeners {
    _commit: Registration,
    _destroy: Registration,
}

/// One live Xwayland surface's listeners.
///
/// The fixed set is linked by `on_new_xwayland_surface` on the
/// `wlr_xwayland_surface`'s own signals — those exist for the window's whole
/// life. The `_map`/`_unmap` pair is different: it lives on the *content*
/// `wlr_surface`, which only exists between `associate` and `unassociate`, so
/// `on_xwayland_surface_associate` fills those two slots and
/// `on_xwayland_surface_dissociate` clears them (dropping, and so unlinking,
/// the two registrations before wlroots frees that surface). A window that
/// re-associates gets a fresh pair.
///
/// Field order is not load-bearing, as for [`ToplevelListeners`]: nothing here
/// owns the `Bound` any other recovers its session from — every callback reads
/// its [`XwaylandSurfaceId`] from its own [`BoundKind::Xwayland`].
#[cfg(wlr_has_xwayland)]
struct XwaylandSurfaceListeners {
    _associate: Registration,
    _dissociate: Registration,
    _destroy: Registration,
    _set_title: Registration,
    _set_class: Registration,
    _set_decorations: Registration,
    _request_configure: Registration,
    _request_move: Registration,
    _request_resize: Registration,
    _request_maximize: Registration,
    _request_fullscreen: Registration,
    _request_minimize: Registration,
    _request_activate: Registration,
    _set_override_redirect: Registration,
    _map_request: Registration,
    /// The content surface's `map`, linked on `associate`, dropped on
    /// `dissociate`. `None` while the window has no associated surface.
    _map: Option<Registration>,
    /// The content surface's `unmap`, paired with `_map`.
    _unmap: Option<Registration>,
    /// The content surface's `commit`, linked on `associate`, dropped on
    /// `dissociate`. Exists only to keep the output frame clock alive across an
    /// xwayland window's map handshake: an xwayland surface renders its first
    /// buffer only once its initial bufferless commit's `wl_surface.frame`
    /// callback is answered, and that callback is delivered from an output
    /// commit driven by a scheduled frame. On an undamaged headless output
    /// nothing re-arms that frame after boot, so under CPU contention the
    /// callback can starve and the window hangs unmapped. This listener
    /// schedules a frame on each pre-map commit — bounded to the one or two
    /// commits of the handshake (Xwayland's own commits drive it, not the
    /// compositor, so it never busy-loops), and self-limiting: it does nothing
    /// once the surface is mapped.
    _commit: Option<Registration>,
}

/// Clears `Runtime`'s layer-surface table when the `run_inner` call holding
/// this guard returns, on every exit path. Mirrors [`ToplevelTableGuard`]
/// exactly, for the identical reason: see
/// `Runtime::clear_layer_surfaces`'s own doc.
struct LayerSurfaceTableGuard<'r>(&'r Runtime);

impl Drop for LayerSurfaceTableGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_layer_surfaces();
    }
}

/// Clears `Runtime`'s toplevel tables when the `run_inner` call holding this
/// guard returns, on every exit path. See `Runtime::clear_toplevels`'s own
/// doc for why a `ToplevelId` must not outlive the `run_all` call that
/// announced it, and `run_inner`'s call site for why this is a `Drop` guard
/// rather than a statement at the end of the function (an early `?` return
/// would skip it).
struct ToplevelTableGuard<'r>(&'r Runtime);

impl Drop for ToplevelTableGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_toplevels();
    }
}

/// Clears `Runtime`'s popup table when the `run_inner` call holding this guard
/// returns, on every exit path. Mirrors [`ToplevelTableGuard`] exactly, for the
/// identical reason: see `Runtime::clear_popups`'s own doc — the per-popup
/// destroy listener that would otherwise remove a stale row is itself torn
/// down with this call's `Session`.
struct PopupTableGuard<'r>(&'r Runtime);

impl Drop for PopupTableGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_popups();
    }
}

/// Clears `Runtime`'s generic-surface table when the `run_inner` call holding
/// this guard returns, on every exit path. Mirrors [`ToplevelTableGuard`]
/// exactly, for the identical reason: see `Runtime::clear_surfaces`'s own doc
/// — the per-surface destroy listener that would otherwise remove a stale row
/// is itself torn down with this call's `Session`.
struct SurfaceTableGuard<'r>(&'r Runtime);

impl Drop for SurfaceTableGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_surfaces();
    }
}

/// Clears `Runtime`'s Xwayland-surface table when the `run_inner` call holding
/// this guard returns, on every exit path. Mirrors [`ToplevelTableGuard`]
/// exactly, for the identical reason: see
/// `Runtime::clear_xwayland_surfaces`'s own doc.
#[cfg(wlr_has_xwayland)]
struct XwaylandSurfaceTableGuard<'r>(&'r Runtime);

#[cfg(wlr_has_xwayland)]
impl Drop for XwaylandSurfaceTableGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_xwayland_surfaces();
    }
}

/// Clears `Runtime`'s `outputs` table when the `run_inner` call holding this
/// guard returns, on every exit path. Mirrors [`ToplevelTableGuard`] exactly,
/// for the identical reason: see `Runtime::clear_outputs`'s own doc.
struct OutputTableGuard<'r>(&'r Runtime);

impl Drop for OutputTableGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_outputs();
    }
}

/// Has `Runtime` forget the client objects that only this run's listeners
/// watch, when the `run_inner` call holding this guard returns, on every exit
/// path. See `Runtime::forget_run_objects`.
struct RunObjectsGuard<'r>(&'r Runtime);

impl Drop for RunObjectsGuard<'_> {
    fn drop(&mut self) {
        self.0.forget_run_objects();
    }
}

/// Clears `Runtime`'s `live_sources` table when the `run_inner` call holding
/// this guard returns, on every exit path — the same "declared once,
/// registered and torn down per run" rule [`ToplevelTableGuard`] enforces
/// for toplevels. The sources themselves are already removed from the event
/// loop by this point, each by its own [`FdRegistration`]'s `Drop`; this
/// only stops the table naming a `SourceId` whose registration is gone,
/// which would otherwise let a later [`Runtime::remove_fd`] attempt a
/// second `wl_event_source_remove` on it.
struct LiveSourcesGuard<'r>(&'r Runtime);

impl Drop for LiveSourcesGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_live_sources();
    }
}

thread_local! {
    /// Set while a [`Backend::run`] call is on the stack.
    ///
    /// Thread-scoped rather than a field of the [`Backend`], because the hazard
    /// is two dispatchers over one `&mut S` and nothing ties the second `run` to
    /// the same backend: a handler holding a `&Backend` for a *different*
    /// backend reaches it just as easily, and the aliasing is identical. A
    /// per-backend flag would miss that. Thread-scoped is as wide as this can
    /// usefully go — wlroots' event loop is single-threaded, and two threads
    /// each driving their own display are genuinely independent.
    static RUNNING: Cell<bool> = const { Cell::new(false) };
}

/// Marks [`Backend::run`] as being on the stack, and clears the mark on the way
/// out — including the `?` paths, which is why it is a guard and not a pair of
/// assignments.
///
/// The sibling of `dispatch.rs`'s handler guard, and deliberately not merged
/// with it: this one spans a whole `run` call and refuses a second `run`, while
/// that one spans a single handler delivery and refuses the event loop being
/// driven from inside it. `run` itself drives the loop, so one flag could not
/// serve both — it would have to be clear for the very call the other exists to
/// forbid.
struct ReentryGuard {
    /// Nothing to hold; the field exists only so the guard cannot be
    /// constructed without going through [`ReentryGuard::acquire`].
    _private: (),
}

impl ReentryGuard {
    fn acquire() -> Result<Self> {
        RUNNING.with(|running| {
            if running.get() {
                return Err(Error::Reentrant("Backend::run"));
            }
            running.set(true);
            Ok(ReentryGuard { _private: () })
        })
    }
}

impl Drop for ReentryGuard {
    fn drop(&mut self) {
        // Only ever reached for a guard that `acquire` handed out, so this
        // never clears a flag it did not set: the failing path returns before
        // constructing one.
        RUNNING.with(|running| running.set(false));
    }
}

impl<'d> Backend<'d> {
    /// Create whichever backend suits the environment.
    pub fn autocreate(loop_: &EventLoop<'d>) -> Result<Self> {
        // SAFETY: the borrow guarantees the loop is live. Null for
        // `session_ptr` only suppresses the out-parameter: wlroots still
        // creates and owns a session when the chosen backend needs one, so the
        // DRM and libinput backends are unaffected and nothing is leaked or
        // left un-torn-down. The only consequence is that this crate holds no
        // session handle, which it has no API to use yet.
        let raw = unsafe { sys::wlr_backend_autocreate(loop_.as_ptr(), std::ptr::null_mut()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_backend_autocreate"))?;

        let alive = Rc::new(Cell::new(true));

        // Registered here, not in `run`, so the flag is trustworthy for the
        // backend's whole life rather than only while a handler loop happens to
        // be running. A consumer can drive `EventLoop::dispatch` directly, and
        // the DRM unplug that kills a multi-backend does not wait for `run`.
        //
        // SAFETY: `wlr_backend_autocreate` returned non-null, so `events.destroy`
        // is an initialised signal on a live backend. The backend is not
        // required to outlive this registration, because `on_owner_destroy`
        // clears `alive` before wlroots frees it. `alive` is heap-allocated
        // behind an `Rc`, so moving the `Backend` returned below neither moves
        // the flag nor re-tags it (see the field's own comment), and the
        // `_death_watch` field is declared before `alive` so it drops — and so
        // reads the flag — while the flag is still there. A null `session`
        // tells `on_owner_destroy` that there is no other listener to unlink.
        let death_watch = unsafe {
            Registration::link_bare(
                &raw mut (*raw.as_ptr()).events.destroy,
                on_owner_destroy,
                std::ptr::null(),
                &raw const *alive,
            )
        };

        Ok(Backend {
            raw,
            _death_watch: death_watch,
            alive,
            started: Cell::new(false),
            // Kept from the loop we were created on, rather than asked for
            // again at `run` time — see the field's own comment.
            loop_: loop_.as_non_null(),
            _loop: PhantomData,
        })
    }

    /// The raw backend, for the in-crate callers that pass it to wlroots.
    ///
    /// Callers must have established liveness themselves (`alive_or_err`);
    /// this deliberately does not check, because its callers are inside
    /// operations that already did. [`Runtime::init_graphics`](crate::Runtime::init_graphics)
    /// is one of those callers: it runs before any run, when the backend is
    /// necessarily alive (nothing has had the chance to kill it yet).
    pub(crate) fn as_ptr(&self) -> *mut sys::wlr_backend {
        self.raw.as_ptr()
    }

    /// The liveness gate, for in-crate callers outside this module that take a
    /// `&Backend` from a consumer at an arbitrary moment —
    /// [`Renderer::autocreate`](crate::Renderer::autocreate) is one, and unlike
    /// `init_graphics` it can be called after a DRM unplug has already killed
    /// the backend.
    pub(crate) fn alive_or_err(&self) -> Result<()> {
        alive_or_err(&self.alive)
    }

    /// Clone the liveness flag for owners that outlive any single call.
    /// `SwapchainManager` keeps one so `apply` and `Drop` can refuse a dead
    /// backend instead of walking its freed outputs.
    pub(crate) fn alive_flag(&self) -> Rc<Cell<bool>> {
        self.alive.clone()
    }

    /// Start the backend, at most once.
    ///
    /// Deliberately **not** public, and that is a decision rather than an
    /// oversight. wlroots' own header warns that starting "may signal new_input
    /// or new_output immediately", and it means it: the headless backend
    /// announces every output it already holds from *inside*
    /// `wlr_backend_start`. Handlers are installed by [`Backend::run`], so a
    /// consumer who could start the backend first would install them one call
    /// too late and never hear about those outputs — and the symptom would be
    /// silence, not an error. Only `run` may start the backend, so that
    /// sequence cannot be written.
    ///
    /// Returning an error from a public `start` was the alternative and is
    /// worse: it would make the *harmless* `start(); run();` fail loudly for
    /// something `run` goes on to do correctly.
    ///
    /// The idempotence is load-bearing, not tidiness: a second
    /// `wlr_backend_start` re-announces every existing output, so `run` called
    /// twice would deliver a duplicate `new_output` for each.
    fn ensure_started(&self) -> Result<()> {
        alive_or_err(&self.alive)?;
        if self.started.get() {
            return Ok(());
        }

        // SAFETY: `raw` is `NonNull`, is only ever set by `autocreate` from a
        // successful `wlr_backend_autocreate`, and is never reassigned — so the
        // only question is whether the backend has since been freed, and the
        // check above is what answers it. wlroots emits `events.destroy` before
        // freeing, `autocreate` has been listening on it since the backend
        // existed, and the flag is cleared and read on the same single thread,
        // so nothing can free the backend between that check and this call.
        //
        // Note the display's lifetime is *not* the justification: `'d` bounds
        // when teardown happens at the latest, but a primary DRM device being
        // unplugged frees the backend independently of the display (see rule 2
        // in the module header).
        if unsafe { sys::wlr_backend_start(self.raw.as_ptr()) } {
            self.started.set(true);
            Ok(())
        } else {
            Err(Error::Operation("wlr_backend_start"))
        }
    }

    /// Wire up handlers, start the backend, and dispatch `iterations` turns of
    /// the event loop.
    ///
    /// Prefer [`Backend::run_all`] for a real compositor: `run` never installs
    /// fd sources, the xdg-shell, or the seat, and does not flush clients.
    /// `run` remains the minimal output-only path and is kept forever.
    ///
    /// This is the only thing that starts a backend, and it starts it *after*
    /// installing handlers, because `wlr_backend_start` announces the outputs a
    /// backend already has synchronously, before it returns. Starting is done
    /// once however many times this is called.
    ///
    /// The loop dispatched is the one this backend was created on, which is
    /// why nothing here asks for a display: the backend keeps that pointer, so
    /// there is no second value that could disagree with it.
    ///
    /// `iterations` is a count rather than a block-forever loop, and that is a
    /// deliberate interim shape rather than the final API: a blocking
    /// `run_forever` needs signal handling to be interruptible, which belongs
    /// with a later slice, and adding it then is a new method rather than a
    /// change to this one. So do **not** build around `u32::MAX` as a way to
    /// spell "run until quit" — it will spin the loop the same way any other
    /// count does, and the blocking entry point is coming.
    ///
    /// # Panics
    ///
    /// Never directly, but a panic escaping one of `state`'s handler methods
    /// aborts the process; see [`OutputHandler`]'s own documentation.
    ///
    /// Handlers are installed for the duration of this call only: the `frame`
    /// and `destroy` listeners for every output announced during it live in a
    /// `Session` local to the call, and unlink when that `Session` drops at
    /// the end of it. A later `run` does not relink them — and
    /// `ensure_started` short-circuits once the backend has started, so
    /// nothing re-announces those outputs either — so no further event,
    /// including `destroyed`, is ever delivered for an output announced by an
    /// earlier `run`. In practice that means one `run`.
    ///
    /// # Errors
    ///
    /// [`Error::Destroyed`] if the backend destroyed itself — either before
    /// this call, or during one of the dispatch turns. wlroots' multi-backend
    /// does that when a primary underlying backend goes away, so it is an
    /// ordinary hardware event rather than a programming error. Once it
    /// happens, every later call on this `Backend` fails the same way; the
    /// value is inert and should be dropped.
    ///
    /// [`Error::Reentrant`] if called from inside one of its own handlers.
    /// A consumer whose state holds a `&Backend` can reach this — nothing in
    /// the signature stops them — and it has to be refused rather than
    /// tolerated: a second `run` would build a second dispatcher over the same
    /// `&mut S`, and two dispatchers cannot see each other's reentrancy
    /// guard, so the `&mut S` the outer call is holding would be aliased. (It
    /// would also install a second `new_output` listener and duplicate every
    /// announcement, but that is only the visible symptom.)
    ///
    /// [`Error::Operation`] if `wlr_backend_start` fails, or if a dispatch
    /// turn's `wl_event_loop_dispatch` fails; the two are distinguished by the
    /// error's payload but not by which variant is returned.
    pub fn run<S: OutputHandler>(&self, state: &mut S, iterations: u32) -> Result<()> {
        // `run` predates `Runtime` and its signature is frozen at `S:
        // OutputHandler`, so it makes a private, empty one: it declares no fd
        // sources, `no_fd_sources` registers nothing from it, and `deliver`
        // never reaches it for an output event. This is what lets one
        // `Session` type, and one `run_inner`, serve both entry points
        // without widening `run`'s own bound.
        let runtime = Runtime::new()?;
        self.run_inner::<S>(
            None,
            state,
            &runtime,
            Until::Turns(iterations),
            RunHooks {
                deliver: deliver::<S>,
                should_stop: never_stop::<S>,
                register_sources: no_fd_sources::<S>,
                register_extra: no_extra::<S>,
                install_scene_observer: no_scene_observer::<S>,
            },
        )
    }

    /// Wire up every handler trait, start the backend, and dispatch until
    /// `until` says otherwise.
    ///
    /// The superset of [`run`](Backend::run): it delivers output events
    /// identically, and additionally registers the [`Runtime`]'s fd sources —
    /// and, from 0.20.2 and 0.20.3, its xdg shell and its seat — for the
    /// duration of this call. Registration lives with the call and is torn
    /// down when it returns, which is why the runtime holds *declarations*
    /// and this holds the registrations.
    ///
    /// `display` must own this backend's event loop. Nothing in the type
    /// system relates them, so it is checked: the alternative is dispatching
    /// a different display's loop and flushing a different display's clients,
    /// which produces silence rather than an error.
    ///
    /// Every turn ends with [`Display::flush_clients`], because a loop driven
    /// through `wl_event_loop_dispatch` has nothing else that would.
    ///
    /// What clients made in one run is not announced to the next. Pointer
    /// constraints, text inputs and input methods end with the run that they
    /// were made in, and their clients have to make new ones. A session lock
    /// does not: see
    /// [`create_session_lock_manager`](Runtime::create_session_lock_manager).
    ///
    /// # Panics
    ///
    /// Never directly. A panic escaping one of `state`'s handler methods
    /// aborts the process; see [`OutputHandler`]. A panic escaping
    /// [`LoopHandler::should_stop`] unwinds normally, since that one is not
    /// called from C.
    ///
    /// # Errors
    ///
    /// [`Error::Mismatch`] if `display` does not own this backend's loop.
    /// [`Error::Destroyed`], [`Error::Reentrant`] and [`Error::Operation`]
    /// exactly as [`run`](Backend::run) documents them.
    pub fn run_all<S: Handlers>(
        &self,
        display: &Display,
        state: &mut S,
        runtime: &Runtime,
        until: Until,
    ) -> Result<()> {
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        // SAFETY: `display` is live for the call.
        let their_loop = unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_display_get_event_loop,
                display.as_ptr()
            )
        };
        if their_loop != self.loop_.as_ptr() {
            return Err(Error::Mismatch("Backend::run_all"));
        }

        // Debug-only Display-identity bug detector, covering the listener-
        // linking hazard `Runtime::create_xdg_shell`'s own doc names: this
        // call is about to have `run_inner` link `runtime`'s cached xdg-shell/
        // decoration/layer-shell listeners into `display`'s `wl_list`s, and if
        // `runtime` was pinned (by `init_graphics`) to a *different* `Display`,
        // those lists belong to a freed display — a use-after-free with no
        // recovery path. `display` is the authoritative ground truth here (as
        // it is in `init_graphics`), so this compares against it directly
        // rather than against `dispatch::current_display()`, which is not yet
        // set to this call's display at run_all entry. Skipped when
        // `pinned_display` is `0` — `init_graphics` has not run yet (a
        // compositor is free to defer it into a `NewOutput` handler), so there
        // is nothing recorded to compare against — the same "0 means no ground
        // truth, skip rather than treat as agreement" rule the mutator sites
        // apply to `current_display()`. `debug_assert_eq!` rather than a real
        // check, for the reason `RuntimeInner::pinned_display`'s own doc gives.
        let pinned = runtime.inner.pinned_display.get();
        if pinned != 0 {
            debug_assert_eq!(
                pinned,
                display.as_ptr() as usize,
                "Backend::run_all is driving a Runtime pinned (by init_graphics) \
                 to a different Display — its cached shell/decoration/layer-shell \
                 listeners would be linked into a freed display's wl_lists"
            );
        }

        self.run_inner::<S>(
            Some(display),
            state,
            runtime,
            until,
            RunHooks {
                deliver: deliver_all::<S>,
                should_stop: should_stop_of::<S>,
                register_sources: Backend::register_fd_sources::<S>,
                register_extra: Backend::register_toplevel_and_input::<S>,
                install_scene_observer: install_scene_observer::<S>,
            },
        )
    }

    /// The body both entry points share.
    ///
    /// `hooks` bundles what `run` and `run_all` cannot share directly:
    /// `run`'s bound is `OutputHandler` and `run_all`'s is `Handlers`, so one
    /// function cannot name `S::should_stop` or instantiate a
    /// `Handlers`-bound callback without the stricter bound leaking onto
    /// `run`, which is frozen. Each entry point supplies the version that
    /// matches its own bound, and `run`'s versions (`never_stop`,
    /// `no_fd_sources`) are bound by nothing at all.
    fn run_inner<S: OutputHandler>(
        &self,
        display: Option<&Display>,
        state: &mut S,
        runtime: &Runtime,
        until: Until,
        hooks: RunHooks<'d, S>,
    ) -> Result<()> {
        alive_or_err(&self.alive)?;
        // Refused while a handler frame is on the stack — including the one a
        // scene borrow raises.
        //
        // `ReentryGuard` below answers a different question: it consults
        // `RUNNING`, which is set only for the duration of a run, and so
        // catches `run_all` called from inside another `run_all`. It says
        // nothing about a borrow taken *outside* any run, which is the
        // ordinary way a compositor inspects the scene by id — from `main`,
        // before the first run, or between runs. There `RUNNING` is false and
        // this used to proceed:
        //
        // ```ignore
        // rt.with_node(id, |n| { backend.run_all(..)?; n.position() })
        // ```
        //
        // That dispatches clients, lets one unmap its surface, and wlroots
        // frees the node under the live handle — a use-after-free with no
        // `unsafe` written by the consumer, and worse inside
        // `for_each_buffer`, where wlroots is mid-`wl_list_for_each`.
        //
        // The scene borrows raise `IN_HANDLER` precisely so a loop-driving
        // call can refuse, and `EventLoop::dispatch` already did. This is the
        // other loop-driving door, and it was left open.
        if crate::dispatch::in_handler() {
            return Err(Error::Reentrant("Backend::run_all"));
        }
        let _reentry = ReentryGuard::acquire()?;

        // Pins `Runtime`'s Display-identity assert (see `Runtime`'s own doc
        // on the pin) to `display`'s pointer for the life of this call —
        // `None` for `run` (`display` is `None` there; see `DisplayPinGuard`'s
        // own doc). Declared before `session` so it outlives every handler
        // call this function makes, which is the whole window the assert
        // needs covered.
        let _display_pin = DisplayPinGuard::enter(display.map(|d| d.as_ptr() as usize));

        // `state` is consumed into a raw pointer here and never touched as a
        // reference again for the rest of this function, so no `&mut S` is live
        // while a callback delivers through the dispatcher.
        let session = Session {
            dispatcher: Dispatcher::new(&raw mut *state),
            outputs: RefCell::new(HashMap::new()),
            toplevels: RefCell::new(HashMap::new()),
            decorations: RefCell::new(HashMap::new()),
            server_decorations: RefCell::new(HashMap::new()),
            layers: RefCell::new(HashMap::new()),
            popups: RefCell::new(HashMap::new()),
            surfaces: RefCell::new(HashMap::new()),
            inputs: RefCell::new(HashMap::new()),
            drags: RefCell::new(HashMap::new()),
            scene_buffers: RefCell::new(HashMap::new()),
            shortcuts_inhibitors: RefCell::new(HashMap::new()),
            tablet_tools: RefCell::new(HashMap::new()),
            session_locks: RefCell::new(HashMap::new()),
            lock_surfaces: RefCell::new(HashMap::new()),
            pointer_constraints: RefCell::new(HashMap::new()),
            #[cfg(wlr_has_xwayland)]
            xwayland_surfaces: RefCell::new(HashMap::new()),
            applied_heads: RefCell::new(VecDeque::new()),
            runtime,
            deliver: hooks.deliver,
        };

        // Clears `runtime`'s toplevel tables on every exit from this
        // function — normal return, an early `?`, or a panic — because the
        // per-toplevel destroy listener that would otherwise keep them
        // truthful is itself torn down with `session` at the end of this
        // call (see `Runtime::clear_toplevels`'s own doc for the hazard this
        // closes: a `ToplevelId` resolving to memory wlroots already freed,
        // reachable once this function has returned). Declared before the
        // registrations below so it drops *after* they do, though nothing
        // here depends on that relative order — clearing the table touches
        // no signal and nothing any `Registration::drop` reads.
        let _toplevel_table_guard = ToplevelTableGuard(runtime);

        // Popup ids are only meaningful for the call that announced them, for
        // the reason `clear_toplevels` documents at length: the per-popup
        // destroy listener that would remove a stale row is torn down with
        // this call's `Session`. Purged on every exit path, including an
        // early `?` and a panic — this sits with `_toplevel_table_guard` so
        // the two cannot drift apart.
        let _popup_table_guard = PopupTableGuard(runtime);

        // Generic surface ids are only meaningful for the call that announced
        // them, for the reason `clear_surfaces` documents — the same "id good
        // for one run" rule. Purged on every exit path, including an early `?`
        // and a panic.
        let _surface_table_guard = SurfaceTableGuard(runtime);

        // Same reasoning, for `layer_surfaces`; see that guard's own doc.
        let _layer_surface_table_guard = LayerSurfaceTableGuard(runtime);

        // Same reasoning, for `xwayland_surfaces`; see that guard's own doc.
        #[cfg(wlr_has_xwayland)]
        let _xwayland_surface_table_guard = XwaylandSurfaceTableGuard(runtime);

        // Same reasoning, for `outputs`; see that guard's own doc.
        let _output_table_guard = OutputTableGuard(runtime);

        // Same reasoning, for the active constraint and the input method's
        // objects. After `session`, which their listeners name.
        let _run_objects_guard = RunObjectsGuard(runtime);
        runtime.set_keys_running(true);

        // Installs this call's `Session` as the runtime's scene-buffer
        // observer, and clears it again on every exit path. Declared *after*
        // `session`, so it drops before it: the hook holds `session`'s address,
        // and a hook outliving the session it names is exactly the dangling
        // pointer `Runtime::observe_scene_buffer` would follow.
        (hooks.install_scene_observer)(runtime, (&raw const session).cast::<()>());
        let _scene_observer_guard = SceneObserverGuard(runtime);

        // Same reasoning, for the listener on the renderer.
        let _renderer_watch_guard = RendererWatchGuard(runtime);

        // Same reasoning, for `live_sources`; see that guard's own doc.
        // Declared alongside `_toplevel_table_guard` for the same reason:
        // nothing here depends on drop order relative to the registrations
        // below, but declaring the clear-on-exit guards together up front
        // keeps every "cleared on every exit path" table's guard in one
        // place.
        let _live_sources_guard = LiveSourcesGuard(runtime);

        // Declared after `session`, so it drops — and therefore decides
        // about unlinking — while the session it names is still alive. Bound
        // to a named `_new_output` rather than to `_`, which would drop it at
        // the end of its own statement and unregister before the loop ran.
        //
        // SAFETY: the check above establishes the backend is live, so
        // `events.new_output` is an initialised signal; and it is not required
        // to outlive this registration, because the destroy watch installed in
        // `autocreate` clears `self.alive` before wlroots frees it. That flag
        // lives in a box owned by `self`, which outlives this call. `S` never
        // learns of the session, so nothing can hold a reference to it across
        // `emit` — the aliasing condition `Dispatcher::emit` requires — and
        // `on_new_output::<S>` casts the erased pointer back to the very
        // `Session<'_, S>` paired with it here. `session` is a local that is
        // never moved after this point, so the address stays valid for the
        // call.
        let _new_output = unsafe {
            Registration::link_to_backend(
                self.raw,
                &raw mut (*self.raw.as_ptr()).events.new_output,
                on_new_output::<S>,
                (&raw const session).cast::<()>(),
                &raw const *self.alive,
            )
        };

        // Sources are registered here, for this call only. `_sources` is a
        // named binding rather than `_`: binding to `_` would drop the vector
        // — and so remove every source — at the end of this statement.
        let _sources = (hooks.register_sources)(self, runtime, &session)?;

        // Same reasoning as `_sources`, for whatever `run_all` needs beyond
        // fd sources — today just the xdg shell's `new_toplevel` listener,
        // registered only if `create_xdg_shell` was called before this run.
        let _extra = (hooks.register_extra)(self, runtime, &session)?;

        // Only now, with the listeners in place. `wlr_backend_start` announces
        // the backend's existing outputs synchronously, so starting before this
        // point would emit them into an empty signal; see `ensure_started`.
        self.ensure_started()?;

        let mut remaining = match until {
            Until::Turns(n) => Some(n),
            Until::Stop => None,
        };
        // The loop may only block with nothing left undone, as that would wait for
        // whatever happens to wake it: libwayland's idle callbacks have run,
        // every event was delivered, everything was sent to the clients, and
        // `should_stop` was asked after the last handler. `settle` leaves the
        // first three so, and `idle` says whether the last is so too. It is not
        // yet: setting this run up may have called handlers.
        let mut idle = false;

        loop {
            if let Some(0) = remaining {
                return Ok(());
            }
            // Whatever ran since the last turn, and in it, may have left X11 events
            // where nothing looks at them.
            //
            // SAFETY: the display owns the `wlr_xwayland`, and is live for this
            // call. No wlroots call is on the stack here.
            #[cfg(wlr_has_xwayland)]
            let come_back = runtime
                .xwayland_ptr()
                .is_some_and(|xwayland| unsafe { crate::xwm_wake::wake_xwm(xwayland) });
            #[cfg(not(wlr_has_xwayland))]
            let come_back = false;
            let timeout = if !idle || remaining.is_some() {
                0
            } else if come_back {
                // Milliseconds, until X may take something again. Nothing says when
                // it does.
                10
            } else {
                -1
            };
            // Called directly via `wl_event_loop_dispatch`, rather than
            // through `EventLoop::dispatch`, so a signal landing mid-poll
            // (`EINTR`) can be retried with the same timeout instead of
            // surfacing as a spurious `Error::Operation` — libwayland's own
            // `wl_event_loop_dispatch` does not retry this itself, and a
            // compositor process fields plenty of signals (`SIGCHLD` from a
            // reaped client, a `SIGUSR1` a consumer installs) that have
            // nothing to do with the loop having failed.
            //
            // SAFETY: `self.loop_` was taken from the `EventLoop<'d>` handed
            // to `autocreate`, so it names a live loop belonging to a
            // display that outlives `'d` — and `&self` keeps that borrow
            // alive for this call. Dispatching here is not the re-entry
            // `EventLoop::dispatch` refuses: `run_inner` is not a handler,
            // and the flag that refusal consults is set only for the
            // duration of a delivery, strictly inside this call rather than
            // around it.
            loop {
                use sys::wayland_sys::ffi_dispatch;
                #[allow(unused_imports)]
                use sys::wayland_sys::server::*;
                let n = unsafe {
                    ffi_dispatch!(
                        sys::wayland_sys::server::wayland_server_handle(),
                        wl_event_loop_dispatch,
                        self.loop_.as_ptr(),
                        timeout
                    )
                };
                if n >= 0 {
                    break;
                }
                let errno = std::io::Error::last_os_error();
                // `ErrorKind::Interrupted` rather than a hard-coded `4`: the
                // crate has no `libc` dependency to name `EINTR`, and std's
                // own mapping of the raw errno to this kind is exactly the
                // portable spelling of it — no numeric constant pinned in
                // this crate that a future target could falsify.
                if errno.kind() != std::io::ErrorKind::Interrupted {
                    return Err(Error::Operation("wl_event_loop_dispatch"));
                }
                // EINTR: a signal landed mid-poll; retry with the same
                // timeout.
            }
            settle(&session, display);
            // Checked every turn rather than only on entry: a backend that dies
            // mid-loop leaves nothing useful to dispatch, and reporting it is
            // the difference between a consumer learning about an unplugged GPU
            // and silently spinning out the remaining iterations.
            alive_or_err(&self.alive)?;

            // SAFETY: `session.dispatcher.state_ptr()` is the pointer `session`
            // was built with above, from `&raw mut *state` — a live `&mut S`
            // this call itself is still holding, so it is valid and
            // non-dangling regardless of what `hooks.should_stop` does with
            // it. No handler is running at this point — `Dispatcher::emit`
            // clears its guard before returning, and the only calls into
            // `emit` happen inside the `wl_event_loop_dispatch` call above,
            // which has already returned — so `hooks.should_stop` (which
            // derefs the pointer) is the sole reader here and sees no other
            // `&mut S` live. This is the discharge site `state_ptr`'s own
            // doc requires: the caller states, right here, why no handler
            // is on the stack.
            //
            // Run as a handler frame. The paragraph above is true about the
            // *entry* to this call and was mistaken for a statement about the
            // whole of it: `should_stop` is consumer code holding a `&mut S`,
            // and anything it calls that makes wlroots emit a signal used to
            // be delivered synchronously — a second `&mut S` aliasing the one
            // it is running with, and a nested handler free to destroy a node
            // while wlroots is mid-commit. Marking the frame makes those
            // events defer, exactly as they do for every other handler.
            let delivered = session.dispatcher.delivered();
            let stop = session.dispatcher.in_handler_frame(|| unsafe {
                (hooks.should_stop)(session.dispatcher.state_ptr())
            });
            // What it caused, before the run can end.
            //
            // SAFETY: as above, and the frame is over.
            unsafe {
                let deliver = session.deliver;
                session.dispatcher.deliver_deferred(&session, deliver);
            }
            settle(&session, display);
            if stop {
                return Ok(());
            }
            // A handler may have changed the answer.
            idle = session.dispatcher.delivered() == delivered;
            if let Some(n) = remaining.as_mut() {
                *n -= 1;
            }
        }
    }

    /// Register every declared fd source with the loop, for this run.
    fn register_fd_sources<S: Handlers>(
        &self,
        runtime: &Runtime,
        session: &Session<'_, S>,
    ) -> Result<Vec<FdRegistration>> {
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        let mut out = Vec::new();
        // The borrow is released before anything can call back into the
        // runtime: `wl_event_loop_add_fd` does not dispatch, but the rule is
        // absolute here rather than case-by-case, so collect first.
        let declared: Vec<(std::os::fd::RawFd, u32, SourceId)> = {
            let sources = runtime.inner.sources.borrow();
            sources
                .iter()
                .map(|s| (s.fd.as_raw_fd(), s.interest.mask(), s.id))
                .collect()
        };

        for (fd, mask, id) in declared {
            let ctx = Box::new(FdCtx {
                session: (session as *const Session<'_, S>).cast::<()>(),
                id,
            });
            // SAFETY: the loop is live for this call; `ctx` stays boxed and
            // unmoved until the `FdRegistration` below drops, which removes
            // the source first; and `on_fd_ready::<S>` is instantiated at the
            // same `S` the session belongs to.
            let source = unsafe {
                ffi_dispatch!(
                    sys::wayland_sys::server::wayland_server_handle(),
                    wl_event_loop_add_fd,
                    self.loop_.as_ptr(),
                    fd,
                    mask,
                    on_fd_ready::<S>,
                    (&raw const *ctx).cast::<std::ffi::c_void>().cast_mut()
                )
            };
            let Some(non_null) = NonNull::new(source) else {
                return Err(Error::Operation("wl_event_loop_add_fd"));
            };
            // Recorded so `Runtime::remove_fd` can find and remove this
            // registration mid-run; see that method's own doc.
            runtime.record_live_source(id, non_null);
            out.push(FdRegistration {
                source,
                id,
                runtime: runtime.clone(),
                _ctx: ctx,
            });
        }
        Ok(out)
    }

    /// Link the xdg shell's `new_toplevel` listener, if
    /// [`Runtime::create_xdg_shell`](crate::Runtime::create_xdg_shell) was
    /// called before this run, and the backend's `new_input` listener, if
    /// [`Runtime::create_seat`](crate::Runtime::create_seat) was. Either or
    /// both may be absent — a consumer who never creates a shell gets no
    /// toplevels, and one who never creates a seat gets no input, and
    /// neither is an error.
    fn register_toplevel_and_input<S: Handlers>(
        &self,
        runtime: &Runtime,
        session: &Session<'_, S>,
    ) -> Result<Vec<Registration>> {
        let mut regs = Vec::new();

        if let Some(shell) = runtime.xdg_shell_ptr() {
            // SAFETY: `create_xdg_shell` returned a non-null `wlr_xdg_shell`
            // owned by the display, which this call requires to outlive it
            // (see `run_all`'s own doc); `session` is a local that never
            // moves again for the rest of `run_inner`, so the erased pointer
            // stays valid for as long as this registration lives. No
            // liveness flag is needed: the shell's owner (the display)
            // cannot predecease this call.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*shell.as_ptr()).events.new_toplevel,
                    on_new_toplevel::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.xdg_decoration_manager_ptr() {
            // SAFETY: `create_xdg_decoration_manager` returned a non-null
            // `wlr_xdg_decoration_manager_v1` owned by the display, which
            // this call requires to outlive it, exactly as for the xdg
            // shell just above; the same reasoning applies verbatim.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_toplevel_decoration,
                    on_new_toplevel_decoration::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.inner.server_decoration_manager.get() {
            // SAFETY: as for the manager of xdg-decoration just above.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_decoration,
                    on_new_server_decoration::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(shell) = runtime.layer_shell_ptr() {
            // SAFETY: `create_layer_shell` returned a non-null
            // `wlr_layer_shell_v1` owned by the display, which this call
            // requires to outlive it, exactly as for the xdg shell above;
            // the same reasoning applies verbatim.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*shell.as_ptr()).events.new_surface,
                    on_new_layer_surface::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        // Not among `regs`: the renderer can change during the run, and with it
        // the signal. `RendererWatchGuard` takes this back.
        runtime.inner.lost_delivery.set(Some((
            on_renderer_lost::<S>,
            (session as *const Session<'_, S>).cast::<()>(),
        )));
        runtime.watch_renderer();

        if runtime.seat_ptr().is_some() {
            // SAFETY: the backend is live (`run_inner` checked `alive_or_err`
            // on entry, before this hook runs), so `events.new_input` is an
            // initialised signal; and the registration is not required to
            // outlive the backend, because `self.alive` — cleared by
            // `on_owner_destroy` before wlroots frees anything — is passed
            // as the liveness flag. `session` is paired with `on_new_input`
            // at the same `S`, as above.
            regs.extend(unsafe {
                Registration::link_to_backend(
                    self.raw,
                    &raw mut (*self.raw.as_ptr()).events.new_input,
                    on_new_input::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    &raw const *self.alive,
                )
            });
        }

        if let Some(seat) = runtime.seat_ptr() {
            // SAFETY: `create_seat` returned a non-null `wlr_seat` owned by the
            // display, which this call requires to outlive it, exactly as for
            // the xdg shell above — so a null liveness flag is correct (the
            // seat's owner, the display, cannot predecease this call). These
            // are the `request_set_selection` / `request_set_primary_selection`
            // signals a focused client raises to own the clipboard / primary
            // selection; each handler is paired with `on_request_set_*` at the
            // same `S`, as above.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).events.request_set_selection,
                    on_request_set_selection::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).events.request_set_primary_selection,
                    on_request_set_primary_selection::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            // `request_start_drag`/`start_drag`: a client asking to start a
            // drag-and-drop operation, and wlroots confirming one actually
            // started. Same liveness reasoning as the selection signals just
            // above — the seat is display-owned, so a null liveness flag is
            // correct.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).events.request_start_drag,
                    on_request_start_drag::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).events.keyboard_grab_end,
                    on_keyboard_grab_end::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).events.pointer_grab_end,
                    on_pointer_grab_end::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).events.touch_grab_begin,
                    on_touch_grab_begin::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).events.start_drag,
                    on_start_drag::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            // `pointer_state.events.focus_change`: wlroots telling us the
            // pointer entered a different surface, or none. Same liveness
            // reasoning as the seat signals just above — `pointer_state` is
            // an inline field of the display-owned seat, so a null liveness
            // flag is correct. `on_pointer_focus_change` drops any cursor
            // shape the previously-focused client had named.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).pointer_state.events.focus_change,
                    on_pointer_focus_change::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            // The seat's own `destroy`: `on_seat_destroy` evicts the tracked
            // cursor and resets its mapping/image tracking, so no entry
            // names an object the dying seat takes with it — the cursor was
            // created with the seat and dies with it, and a `wlr_cursor`
            // exposes no per-object destroy signal of its own.
            regs.push(unsafe {
                // SAFETY: `create_seat` returned a non-null `wlr_seat` owned
                // by the display, which this call requires to outlive it —
                // same ownership and liveness reasoning as the seat signals
                // above, so a null liveness flag is correct. `session` is
                // paired with `on_seat_destroy` at the same `S`, as above.
                Registration::link_bare(
                    &raw mut (*seat.as_ptr()).events.destroy,
                    on_seat_destroy::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.virtual_keyboard_manager_ptr() {
            // SAFETY: `create_virtual_keyboard_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it, exactly as for the xdg shell above — null liveness is correct.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_virtual_keyboard,
                    on_new_virtual_keyboard::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            // The manager's own `destroy`:
            // `on_virtual_keyboard_manager_destroy` clears whatever virtual
            // keyboards are still tracked, so no entry names an object the
            // dying manager takes with it. Same ownership and liveness
            // reasoning as the `new_virtual_keyboard` listener above.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.destroy,
                    on_virtual_keyboard_manager_destroy::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.virtual_pointer_manager_ptr() {
            // SAFETY: `create_virtual_pointer_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it, exactly as for the xdg shell above — null liveness is correct.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_virtual_pointer,
                    on_new_virtual_pointer::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            // The manager's own `destroy`:
            // `on_virtual_pointer_manager_destroy` clears whatever virtual
            // pointers are still tracked, so no entry names an object the
            // dying manager takes with it. Same ownership and liveness
            // reasoning as the `new_virtual_pointer` listener above.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.destroy,
                    on_virtual_pointer_manager_destroy::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.transient_seat_manager_ptr() {
            // SAFETY: `create_transient_seat_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it, exactly as for the xdg shell above — null liveness is correct.
            // This is the `create_seat` signal a client raises to ask for a
            // seat of its own; `on_new_transient_seat` records the pending
            // request for the compositor to answer or refuse.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.create_seat,
                    on_new_transient_seat::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            // The manager's own `destroy`: `on_transient_seat_manager_destroy`
            // clears whatever requests are still pending, so no entry names
            // an object the dying manager takes with it. Same ownership and
            // liveness reasoning as the `create_seat` listener above.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.destroy,
                    on_transient_seat_manager_destroy::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.idle_inhibit_manager_ptr() {
            // SAFETY: `create_idle_inhibit_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it, exactly as for the xdg shell above — null liveness is correct.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_inhibitor,
                    on_new_idle_inhibitor::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.shortcuts_inhibit_manager_ptr() {
            // SAFETY: `create_shortcuts_inhibit_manager` returned a non-null
            // manager owned by the display — same reasoning, null liveness.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_inhibitor,
                    on_new_shortcuts_inhibitor::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            // The manager's own `destroy`:
            // `on_shortcuts_inhibit_manager_destroy` clears whatever
            // inhibitors are still tracked, so no entry names an object the
            // dying manager takes with it. Same ownership and liveness
            // reasoning as the `new_inhibitor` listener above.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.destroy,
                    on_shortcuts_inhibit_manager_destroy::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        // The tablet manager has no `new_*` signal of its own: tools and pads
        // arrive as input devices (`WLR_INPUT_DEVICE_TABLET` /
        // `WLR_INPUT_DEVICE_TABLET_PAD`), wired up in `on_new_input`, which
        // consults the manager through `tablet_manager_ptr` when creating
        // their v2 objects. Nothing to link here; the manager is
        // display-owned like every other manager global.

        if let Some(manager) = runtime.session_lock_manager_ptr() {
            // SAFETY: `create_session_lock_manager` returned a non-null manager
            // owned by the display, which this call requires to outlive it,
            // exactly as for the xdg shell above — null liveness is correct.
            // This is the `new_lock` signal a locker raises to lock the
            // session; `on_new_session_lock` enters the locked state.
            runtime.inner.run_takes_locks.set(true);
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_lock,
                    on_new_session_lock::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.security_context_manager_ptr() {
            // SAFETY: `create_security_context_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it — null liveness is correct. This is the `commit` signal a
            // sandbox client raises via `wp_security_context_v1.commit`;
            // `on_security_context_commit` copies the metadata out and fans it
            // out to the handler as an owned value.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.commit,
                    on_security_context_commit::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.pointer_constraints_manager_ptr() {
            // SAFETY: `create_pointer_constraints_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it, exactly as for the xdg shell above — null liveness is correct.
            // This is the `new_constraint` signal wlroots raises when a client
            // confines or locks the pointer to a surface region;
            // `on_new_pointer_constraint` records the constraint's lifecycle.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_constraint,
                    on_new_pointer_constraint::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.text_input_manager_ptr() {
            // SAFETY: `create_text_input_manager` returned a non-null manager
            // owned by the display, which this call requires to outlive it,
            // exactly as for the xdg shell above — null liveness is correct.
            // This is the `new_text_input` signal wlroots raises when a client
            // binds `zwp_text_input_v3`; `on_new_text_input` tracks it.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_text_input,
                    on_new_text_input::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.input_method_manager_ptr() {
            // SAFETY: `create_input_method_manager` returned a non-null manager
            // owned by the display, which this call requires to outlive it,
            // exactly as for the xdg shell above — null liveness is correct.
            // This is the `new_input_method` signal wlroots raises when a client
            // binds `zwp_input_method_v2`; `on_new_input_method` tracks the first
            // and refuses any second (decision #3).
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.new_input_method,
                    on_new_input_method::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.cursor_shape_manager_ptr() {
            // SAFETY: `create_cursor_shape_manager` returned a non-null manager
            // owned by the display, which this call requires to outlive it,
            // exactly as for the xdg shell above — null liveness is correct.
            // This is the `request_set_shape` signal a client raises via
            // `wp_cursor_shape_device_v1.set_shape`; `on_request_set_shape`
            // fans it out to the handler, which decides whether and how to
            // apply it (typically via `Runtime::set_cursor_shape`).
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.request_set_shape,
                    on_request_set_shape::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.xdg_activation_manager_ptr() {
            // SAFETY: `create_xdg_activation_manager` returned a non-null
            // manager owned by the display, which this call requires to
            // outlive it, exactly as for the xdg shell above — null liveness
            // is correct. This is the `request_activate` signal a client
            // raises via `xdg_activation_v1.activate`; `on_request_activate`
            // fans it out to the handler, which applies its own focus-steal
            // policy.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.request_activate,
                    on_request_activate::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.xdg_system_bell_ptr() {
            // SAFETY: `create_xdg_system_bell` returned a non-null manager
            // owned by the display, which this call requires to outlive it —
            // null liveness is correct. This is the `ring` signal a client
            // raises via `xdg_system_bell_v1.ring`; `on_system_bell_ring` fans
            // it out to the handler, which decides whether to make a sound.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.ring,
                    on_system_bell_ring::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.ext_workspace_manager_ptr() {
            // SAFETY: `create_ext_workspace_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it — null liveness is correct. This is the `commit` signal a
            // client raises via `ext_workspace_manager_v1.commit`;
            // `on_workspace_commit` copies the batched requests out and fans
            // them out to the handler.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.commit,
                    on_workspace_commit::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.xdg_toplevel_icon_manager_ptr() {
            // SAFETY: `create_xdg_toplevel_icon_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it — null liveness is correct. This is the `set_icon` signal a
            // client raises via `xdg_toplevel_icon_manager_v1.set_icon`;
            // `on_toplevel_icon_changed` takes its own reference to the icon
            // and fans it out to the handler as an owned handle.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.set_icon,
                    on_toplevel_icon_changed::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.xdg_toplevel_tag_manager_ptr() {
            // SAFETY: `create_xdg_toplevel_tag_manager` returned a non-null
            // manager owned by the display, which this call requires to outlive
            // it — null liveness is correct. These are the `set_tag` and
            // `set_description` signals a client raises via
            // `xdg_toplevel_tag_manager_v1.set_toplevel_tag`/`_description`;
            // the callbacks copy the strings out at emission time.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.set_tag,
                    on_toplevel_tag_changed::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.set_description,
                    on_toplevel_description_changed::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.gamma_control_manager_ptr() {
            // SAFETY: `create_gamma_control_manager` returned a non-null
            // manager owned by the display, which this call requires to
            // outlive it, exactly as for the xdg shell above — null liveness
            // is correct. `create_gamma_control_manager` already wired this
            // manager into the runtime's scene
            // (`wlr_scene_set_gamma_control_manager_v1`), which applies every
            // ramp and signals `failed`/`destroy` on its own; this listener
            // on the same `set_gamma` signal is purely a notification fan-out
            // to `on_gamma_control_set_gamma`, which does not touch the
            // control itself.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.set_gamma,
                    on_gamma_control_set_gamma::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.output_manager_ptr() {
            // SAFETY: `create_output_manager` returned a non-null manager owned
            // by the display, which this call requires to outlive it, exactly
            // as for the xdg shell above — null liveness is correct. These are
            // the `apply`/`test` signals wlroots raises when a client requests
            // a configuration; both handlers process the borrowed
            // `wlr_output_configuration_v1` synchronously and destroy it before
            // returning (the compositor owns it — see the handlers' own docs),
            // so no borrowed config crosses into deferred delivery.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.apply,
                    on_output_manager_apply::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.test,
                    on_output_manager_test::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        if let Some(manager) = runtime.power_manager_ptr() {
            // SAFETY: `create_power_manager` returned a non-null manager that
            // the display owns and destroys with itself, and this call
            // requires the display to outlive the returned `Registration`s —
            // the same display-ownership rule every manager block above
            // states. The session pointer pairs this instantiation's `S`,
            // and null liveness is correct for the same reason. This is the
            // `set_mode` signal wlroots raises when a client requests a
            // power mode; the handler snapshots the output id plus the mode
            // (both owned scalars) and emits, so nothing borrowed crosses
            // into deferred delivery.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*manager.as_ptr()).events.set_mode,
                    on_output_power_set_mode::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        #[cfg(wlr_has_xwayland)]
        if let Some(xwayland) = runtime.xwayland_ptr() {
            // SAFETY: `create_xwayland` returned a non-null `wlr_xwayland` owned
            // by the display, which this call requires to outlive it, exactly
            // as for the xdg shell above — null liveness is correct. `ready`
            // fires when the X server and its `xwm` are up; `new_surface`
            // announces each X11 window. Both handlers are paired with
            // `session` at the same `S`, as above.
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*xwayland.as_ptr()).events.ready,
                    on_xwayland_ready::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
            regs.push(unsafe {
                Registration::link_bare(
                    &raw mut (*xwayland.as_ptr()).events.new_surface,
                    on_new_xwayland_surface::<S>,
                    (session as *const Session<'_, S>).cast::<()>(),
                    std::ptr::null(),
                )
            });
        }

        // Last, as it may call the handler.
        // SAFETY: `session` is this run's.
        unsafe { resume_session_lock(session) };

        Ok(regs)
    }
}

/// How long [`Backend::run_all`] keeps dispatching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Until {
    /// Dispatch exactly this many turns without blocking (a zero timeout),
    /// the shape [`Backend::run`] has always had. Use this in tests: a run
    /// that nothing ever stops still returns.
    Turns(u32),
    /// Go on until [`LoopHandler::should_stop`] returns `true`, and block while
    /// there is nothing to do. The first turn does not block, nor does one after
    /// a handler was called, so that `should_stop` is asked about that first.
    ///
    /// This is the shape a real compositor wants — the process sleeps between
    /// events instead of spinning — and it is why `should_stop` exists at all.
    /// A consumer with no way to set their stop condition will hang here.
    Stop,
}

/// The callbacks `run_inner` needs but cannot choose itself, bundled so
/// `run_inner` takes one struct instead of trailing `fn` parameters (which is
/// what it used to do, and what tripped `clippy::too_many_arguments` — a real
/// signal here, not noise to silence: unrelated callbacks are easy to pass in
/// the wrong order, and a named field cannot be).
///
/// See `run_inner`'s own doc comment for why these are parameters at all
/// rather than being chosen inside it.
struct RunHooks<'d, S> {
    deliver: fn(&Session<'_, S>, &mut S, Event),

    /// # Safety
    ///
    /// The caller must pass a pointer that is valid to dereference as `&mut S`
    /// for the duration of the call, and must not have any other live
    /// reference to the same `S` at the time of the call — the same
    /// obligation [`Dispatcher::state_ptr`] itself declines to discharge.
    /// `unsafe fn` rather than a safe one taking the same pointer, precisely
    /// so that obligation cannot be met silently: every caller of a value in
    /// this field writes its own `unsafe` block and its own justification —
    /// see `run_inner`'s call site — rather than inheriting one written here
    /// that may not hold for a pointer this field was never shown.
    should_stop: unsafe fn(*mut S) -> bool,
    register_sources: fn(&Backend<'d>, &Runtime, &Session<'_, S>) -> Result<Vec<FdRegistration>>,

    /// Whatever `run_all` needs registered beyond fd sources — the xdg
    /// shell's `new_toplevel` listener today, the seat and the backend's own
    /// `new_input` in later releases. `run`'s slot registers nothing, for the
    /// same reason `register_sources`'s does not: `run`'s bound is
    /// `OutputHandler`, which cannot instantiate a `Handlers`-bound callback.
    register_extra: fn(&Backend<'d>, &Runtime, &Session<'_, S>) -> Result<Vec<Registration>>,

    /// Installs this run's runtime-owned handler hooks — the scene-buffer
    /// observer and the foreign-toplevel request observer — so the runtime has
    /// a session to deliver their events through.
    ///
    /// A hook for the same reason `register_extra` is one: the functions it
    /// installs are bound by `Handlers`, and `run`'s bound is `OutputHandler`.
    /// `run`'s slot ([`no_scene_observer`]) installs nothing, which is what
    /// makes `observe_scene_buffer` and a foreign-toplevel request report "no
    /// run to deliver through" rather than linking listeners whose events
    /// `deliver` would drop.
    install_scene_observer: fn(&Runtime, *const ()),
}

/// One boxed fd-source registration: the `wl_event_source` libwayland handed
/// back, plus the context its callback needs.
///
/// Removed from the loop by `Drop`, for the same reason [`Registration`]
/// unlinks there: an early `?` return in the middle of `run_inner` must not
/// leave a live source pointing at a freed context. That removal is
/// conditional — see the `Drop` impl below — because
/// [`Runtime::remove_fd`](crate::Runtime::remove_fd) may have already done
/// it mid-run.
struct FdRegistration {
    source: *mut sys::wl_event_source,
    id: SourceId,
    /// Cloned rather than borrowed — one `Rc` bump (see [`Runtime`]'s own
    /// doc) — so this struct needs no lifetime parameter of its own for
    /// what is otherwise a plain, `'static`-shaped registration handle.
    runtime: Runtime,
    // Declared after `source` so it is dropped after the source is removed,
    // never while libwayland could still dispatch through it.
    _ctx: Box<FdCtx>,
}

#[repr(C)]
struct FdCtx {
    /// An erased `*const Session<'_, S>`, for the `S` this context's
    /// `on_fd_ready::<S>` was instantiated at — the same pairing
    /// [`Bound::session`] documents.
    session: *const (),
    id: SourceId,
}

impl Drop for FdRegistration {
    fn drop(&mut self) {
        // `Runtime::remove_fd` may have already removed this exact source
        // mid-run — the motivating case is a consumer calling it from
        // inside this very source's own `fd_ready`. `take_live_source` is
        // the single choke point that decides which of the two removers
        // actually calls `wl_event_source_remove`; see its own doc. `None`
        // here means `remove_fd` already claimed and removed it, so this
        // teardown has nothing left to do — calling
        // `wl_event_source_remove` a second time would be a use-after-free
        // on a `wl_event_source` libwayland has already freed.
        if self.runtime.take_live_source(self.id).is_none() {
            return;
        }

        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        // SAFETY: `source` came from `wl_event_loop_add_fd` on a loop that
        // outlives this run (the `Display` borrow guarantees it), and the
        // `take_live_source` call above establishes this is the first (and
        // by construction, only) removal of it.
        let _ = unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_event_source_remove,
                self.source
            )
        };
    }
}

unsafe extern "C" fn on_fd_ready<S: Handlers>(
    _fd: std::os::raw::c_int,
    mask: u32,
    data: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // SAFETY: libwayland invokes this only for a source `register_fd_sources`
    // registered, whose `data` is the `FdCtx` boxed alongside it — alive
    // because the `FdRegistration` owning both is dropped (removing the
    // source first) before the box is freed. Its `session` is the
    // `*const Session<'_, S>` paired with this instantiation at the same `S`.
    unsafe {
        let ctx = data.cast::<FdCtx>();
        let session = (*ctx).session.cast::<Session<'_, S>>();
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::FdReady((*ctx).id, mask), deliver);
    }
    // libwayland ignores the return value for fd sources; 0 is what every
    // in-tree compositor returns.
    0
}

/// Never stops a run. `run`'s `should_stop` slot: `run`'s bound is
/// `OutputHandler`, which says nothing about `LoopHandler`, so there is no
/// `S::should_stop` to call.
///
/// # Safety
///
/// None beyond what [`RunHooks::should_stop`] documents — this particular
/// implementation happens not to dereference `_state` at all, but it is
/// `unsafe fn` because the *slot* is, and a safe body here would be a
/// misleading precedent for the next fn written to fill it.
unsafe fn never_stop<S>(_state: *mut S) -> bool {
    false
}

/// `run_all`'s `should_stop` slot, deferring to the handler's own answer.
///
/// # Safety
///
/// `state` must be valid to dereference as `&mut S` for the duration of this
/// call, with no other live reference to the same `S` — see
/// [`RunHooks::should_stop`]. This function only reborrows and calls through
/// it; it does not, and cannot, establish that on its own.
unsafe fn should_stop_of<S: LoopHandler>(state: *mut S) -> bool {
    // SAFETY: the caller just discharged exactly this obligation, per this
    // function's own `# Safety` section.
    unsafe { (*state).should_stop() }
}

/// `run`'s `register_sources` slot: `run` makes its own empty [`Runtime`]
/// (see its own doc comment) that nothing ever adds a source to, so there is
/// nothing to register and no need for a `Handlers` bound to do it with.
fn no_fd_sources<S>(
    _backend: &Backend<'_>,
    _runtime: &Runtime,
    _session: &Session<'_, S>,
) -> Result<Vec<FdRegistration>> {
    Ok(Vec::new())
}

/// `run`'s `register_extra` slot: for the same reason as `no_fd_sources`,
/// there is nothing to register.
fn no_extra<S>(
    _backend: &Backend<'_>,
    _runtime: &Runtime,
    _session: &Session<'_, S>,
) -> Result<Vec<Registration>> {
    Ok(Vec::new())
}

/// Deliver a foreign-toplevel request through the run that installed the hook.
///
/// The `S`-carrying half of the runtime's
/// [`ForeignToplevelObserver`](crate::foreign_toplevel::ForeignToplevelObserver):
/// a request listener linked into an owned handle calls through this, and it
/// emits the event on that run's dispatcher.
///
/// # Safety
///
/// `session` must be the `*const Session<'_, S>` the run installed alongside
/// this function, and that run must still be on the stack.
unsafe fn deliver_foreign_toplevel_request<S: Handlers>(
    session: *const (),
    request: crate::foreign_toplevel::ForeignToplevelRequest,
) {
    use crate::foreign_toplevel::ForeignToplevelRequest;
    // SAFETY: forwarded from this function's contract; the session is the one
    // this function was installed with and the run is still dispatching.
    unsafe {
        let session = session.cast::<Session<'_, S>>();
        let event = match request {
            ForeignToplevelRequest::Activate { id } => Event::ForeignToplevelActivate(id),
            ForeignToplevelRequest::Close { id } => Event::ForeignToplevelClose(id),
            ForeignToplevelRequest::Maximize { id, maximized } => {
                Event::ForeignToplevelMaximize(id, maximized)
            }
            ForeignToplevelRequest::Minimize { id, minimized } => {
                Event::ForeignToplevelMinimize(id, minimized)
            }
            ForeignToplevelRequest::Fullscreen { id, fullscreen } => {
                Event::ForeignToplevelFullscreen(id, fullscreen)
            }
            ForeignToplevelRequest::SetRectangle {
                id,
                surface,
                x,
                y,
                width,
                height,
            } => Event::ForeignToplevelSetRectangle(id, surface, x, y, width, height),
        };
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(&*session, event, deliver);
    }
}

/// Delivery for `run_all`: every event kind, including the ones `deliver`
/// (which is bound only by `OutputHandler`) cannot route.
fn deliver_all<S: Handlers>(session: &Session<'_, S>, state: &mut S, ev: Event) {
    // Shared output events; anything else falls through to the match below —
    // see the helper's doc for which five and why.
    if deliver_shared_output_event(session, state, &ev) {
        return;
    }
    match ev {
        Event::NewOutput(id) => with_output(session, id, |output| state.new_output(output)),
        Event::OutputFrame(id) => with_output(session, id, |output| state.frame(output)),
        // Handled by the helper above; listed so the match stays exhaustive
        // without a wildcard swallowing future variants.
        Event::OutputCommitted(..)
        | Event::OutputDamaged(..)
        | Event::OutputPrecommitted(..)
        | Event::OutputBound(..)
        | Event::OutputStateRequested(..) => {}
        Event::OutputDestroyed(id) => state.destroyed(id),
        // No id to resolve: the run has one renderer, and the handler is
        // handed the runtime so it can tear the graphics stack down without
        // having kept a clone of it.
        Event::RendererLost => state.renderer_lost(session.runtime),
        Event::RendererReplaced(kind) => state.renderer_replaced(session.runtime, kind),
        Event::FdReady(id, mask) => {
            // Resolving through the runtime rather than carrying the fd in
            // the event is what makes deferral sound here too: a source the
            // runtime no longer knows about simply misses, and the event is
            // dropped instead of naming a closed descriptor.
            let readiness = crate::Readiness::from_mask(mask);
            session
                .runtime
                .with_fd(id, |fd| state.fd_ready(id, fd, readiness));
        }
        Event::NewToplevel(id) => with_toplevel(session, id, |t| state.new_toplevel(t)),
        Event::ToplevelInitialCommit(id) => with_toplevel(session, id, |t| state.initial_commit(t)),
        Event::ToplevelMapped(id) => with_toplevel(session, id, |t| state.mapped(t)),
        Event::ToplevelUnmapped(id) => state.unmapped(id),
        Event::ToplevelTitleChanged(id) => with_toplevel(session, id, |t| state.title_changed(t)),
        Event::ToplevelDestroyed(id) => state.toplevel_destroyed(id),
        Event::ToplevelIconChanged(id, icon) => {
            with_toplevel(session, id, |t| state.toplevel_icon_changed(t, icon))
        }
        Event::ToplevelTagChanged(id, tag) => with_toplevel(session, id, |t| {
            state.toplevel_tag_changed(t, tag.as_deref())
        }),
        Event::ToplevelDescriptionChanged(id, description) => with_toplevel(session, id, |t| {
            state.toplevel_description_changed(t, description.as_deref())
        }),
        Event::RequestMaximize(id, maximize) => {
            with_toplevel(session, id, |t| state.request_maximize(t, maximize));
            // xdg-shell requires an answer to *every* maximize/fullscreen
            // request, whether or not the compositor grants it — and the
            // trait default has no `Runtime` to send one with, so this is
            // the dispatch layer discharging that guarantee instead.
            // Unconditional, not "only if the handler staged nothing":
            // wlroots coalesces a second scheduled configure into whatever
            // the handler above already staged through `Runtime::
            // set_toplevel_*`, so scheduling here as well is harmless, and
            // "harmless every time" is simpler and no less correct than
            // probing for whether it was needed this time.
            session.runtime.configure_toplevel(id);
        }
        Event::RequestFullscreen(id, fullscreen) => {
            with_toplevel(session, id, |t| state.request_fullscreen(t, fullscreen));
            // As above.
            session.runtime.configure_toplevel(id);
        }
        Event::RequestMinimize(id) => state.request_minimize(id),
        Event::RequestMove(id) => state.request_move(id),
        Event::RequestResize(id, edges) => state.request_resize(id, edges),
        Event::RequestShowWindowMenu(id, x, y) => state.request_show_window_menu(id, x, y),
        Event::RequestDecorationMode(id, preference) => {
            // Cleared here, immediately before the handler runs, rather
            // than back in `on_decoration_request_mode` at emit time — see
            // `DecorationEntry::mode_set_this_dispatch`'s own doc. This is
            // what makes clear-then-check correct even if this event is
            // ever deferred (queued behind an outer handler, or delivered
            // from the synthetic "no `request_mode` ever fired" path
            // `on_surface_commit` drives at initial commit): the clear and
            // the check below now bracket exactly one handler invocation,
            // never a different one's.
            session.runtime.clear_decoration_dispatch_flag(id);
            state.request_decoration_mode(id, preference);
            // wlroots requires a mode be set before the initial commit is
            // answered — see `Runtime::set_decoration_mode`'s own doc for
            // how that requirement is actually satisfied (staged, not sent,
            // until the surface is initialized). The handler may have
            // already answered through `Runtime::set_decoration_mode`,
            // which sets this same flag; unlike `RequestMaximize`'s bare
            // configure, this follow-up is *conditional*: sending a second
            // `set_mode` after the handler already sent (or staged) one
            // would tell the client server-side and then, in the same turn,
            // whatever the handler asked for — not "harmless, coalesced"
            // the way a second configure is.
            if !session.runtime.decoration_dispatch_flag(id) {
                session
                    .runtime
                    .set_decoration_mode(id, crate::DecorationMode::ServerSide);
            }
        }
        Event::DecorationCreated(id) => state.decoration_created(id),
        Event::DecorationDestroyed(id) => state.decoration_destroyed(id),
        Event::ServerDecorationChanged(id, mode) => state.server_decoration_changed(id, mode),
        Event::NewLayerSurface(id) => {
            with_layer_surface(session, id, |s| state.new_layer_surface(s))
        }
        Event::LayerSurfaceCommit(id) => {
            with_layer_surface(session, id, |s| state.layer_surface_commit(s))
        }
        Event::LayerSurfaceMapped(id) => state.layer_surface_mapped(id),
        Event::LayerSurfaceUnmapped(id) => state.layer_surface_unmapped(id),
        Event::LayerSurfaceDestroyed(id) => state.layer_surface_destroyed(id),
        Event::NewPopup(id) => with_popup(session, id, |p| state.new_popup(p)),
        Event::PopupInitialCommit(id) => {
            with_popup(session, id, |p| state.popup_initial_commit(p));
            // xdg-shell requires an answer to a popup's first commit or it
            // never maps, and the trait default has no `Runtime` to send one
            // with — so this is the dispatch layer discharging that guarantee,
            // exactly as `RequestMaximize`'s unconditional `configure_toplevel`
            // does for its own. Unconditional, not "only if the handler staged
            // nothing": wlroots coalesces a second scheduled configure into
            // whatever `Runtime::configure_popup` already sent, so scheduling
            // again is harmless, and harmless-every-time is simpler and no less
            // correct than probing.
            //
            // `send_configure` is what skips the call if the surface somehow is
            // not `initialized` — see its own doc for why that guard is a
            // process-abort question and not a tidiness one.
            if let Some(popup) = session.runtime.popup(id) {
                popup.send_configure();
            }
        }
        Event::PopupMapped(id) => state.popup_mapped(id),
        Event::PopupUnmapped(id) => state.popup_unmapped(id),
        Event::PopupReposition(id) => with_popup(session, id, |p| state.popup_reposition(p)),
        Event::PopupDestroyed(id) => state.popup_destroyed(id),
        // Generic surface events. Commit is the one that hands over a handle —
        // the committed size is worth reading, and the surface is still alive
        // for this delivery (the destroy path removes the row first). Mapped,
        // unmapped and destroyed carry the bare id, mirroring their
        // layer-surface counterparts; a deferred delivery that names a surface
        // since destroyed simply misses at `with_surface` (or is harmless as a
        // bare id, the contract every id carries).
        Event::SurfaceCommitted(id) => {
            with_surface(session, id, |surface| state.surface_committed(surface))
        }
        Event::SurfaceMapped(id) => state.surface_mapped(id),
        Event::SurfaceUnmapped(id) => state.surface_unmapped(id),
        Event::SurfaceDestroyed(id) => state.surface_destroyed(id),
        Event::SubsurfaceCreated(parent, child) => state.new_subsurface(parent, child),
        // The four scene-buffer events that name a scene output resolve
        // nothing here: both ids were resolved at emission time, and a handler
        // that gets one for a node or output since destroyed sees every by-id
        // call on it miss, which is the contract those ids carry anyway.
        Event::SceneBufferOutputEnter(node, scene_output) => {
            state.scene_buffer_output_enter(session.runtime, node, scene_output);
        }
        Event::SceneBufferOutputLeave(node, scene_output) => {
            state.scene_buffer_output_leave(session.runtime, node, scene_output);
        }
        Event::SceneBufferOutputsUpdate(node) => {
            state.scene_buffer_outputs_update(session.runtime, node);
        }
        Event::SceneBufferOutputSample(node, scene_output, direct_scanout) => {
            state.scene_buffer_output_sample(session.runtime, node, scene_output, direct_scanout);
        }
        Event::SceneBufferFrameDone(node, scene_output, when) => {
            state.scene_buffer_frame_done(session.runtime, node, scene_output, when);
        }
        Event::Key {
            queued,
            keycode,
            keysym,
            modifiers_raw,
            pressed,
            time_msec,
        } => {
            // Not a safety comment: `modifiers_raw` is the mask read at
            // emission time in `on_key`, carried through the event rather
            // than re-read here, because a deferred key must report the
            // modifiers that were held *when it was pressed* — see
            // `Modifiers::from_mask`'s own doc.
            let modifiers = Modifiers::from_mask(modifiers_raw);
            let ev = KeyEvent::new(keysym, modifiers, pressed, time_msec).with_keycode(keycode);
            session.runtime.ask_about_key(queued, || state.key(&ev));
        }
        Event::PointerMotion {
            x_milli,
            y_milli,
            time_msec,
        } => {
            state.pointer_motion(x_milli as f64 / 1000.0, y_milli as f64 / 1000.0, time_msec);
        }
        Event::PointerButton {
            x_milli,
            y_milli,
            button,
            pressed,
            time_msec,
        } => {
            state.pointer_button(
                x_milli as f64 / 1000.0,
                y_milli as f64 / 1000.0,
                button,
                pressed,
                time_msec,
            );
        }
        Event::PointerAxis {
            x_milli,
            y_milli,
            axis,
            delta_milli,
            delta_discrete,
            source,
            // Carried on the event so it is a faithful record of the wire
            // event, but deliberately not a handler argument: the forwarding
            // to the client happens in `on_pointer_axis`, which reads the
            // wlroots event directly, and "natural scrolling" is a flag the
            // *client* applies to the delta, not a compositor policy input.
            relative_direction: _,
            time_msec,
        } => {
            state.pointer_axis(
                x_milli as f64 / 1000.0,
                y_milli as f64 / 1000.0,
                axis,
                delta_milli as f64 / 1000.0,
                delta_discrete,
                source,
                time_msec,
            );
        }
        Event::RelativeMotion {
            dx_milli,
            dy_milli,
            time_msec,
        } => {
            state.relative_motion(
                dx_milli as f64 / 1000.0,
                dy_milli as f64 / 1000.0,
                time_msec,
            );
        }
        Event::PointerConstraintCommitted(id) => state.pointer_constraint_committed(id),
        Event::GestureBegan(id) => state.gesture_began(id),
        Event::GestureEnded(id) => state.gesture_ended(id),
        Event::TouchDown(id) => state.touch_down(id),
        Event::TouchUp(id) => state.touch_up(id),
        Event::TouchCancelled => state.touch_cancelled(),
        Event::GrabEnded => state.grab_ended(),
        Event::SwitchToggled(id, on) => state.switch_toggled(id, on),
        Event::SessionLockChanged(locked) => {
            session.runtime.inner.told_locked.set(locked);
            state.session_lock_changed(locked);
        }
        Event::SessionLockPresented(presented) => state.session_lock_presented(presented),
        Event::RequestSetShape(device, serial, shape) => {
            state.request_set_shape(device, serial, shape)
        }
        Event::RequestActivate(target, token) => state.request_activate(target, token),
        Event::SystemBellRing(surface) => state.system_bell_ring(surface),
        Event::ForeignToplevelActivate(id) => state.foreign_toplevel_activate(id),
        Event::ForeignToplevelClose(id) => state.foreign_toplevel_close(id),
        Event::ForeignToplevelMaximize(id, maximized) => {
            state.foreign_toplevel_maximize(id, maximized)
        }
        Event::ForeignToplevelMinimize(id, minimized) => {
            state.foreign_toplevel_minimize(id, minimized)
        }
        Event::ForeignToplevelFullscreen(id, fullscreen) => {
            state.foreign_toplevel_fullscreen(id, fullscreen)
        }
        Event::ForeignToplevelSetRectangle(id, surface, x, y, width, height) => {
            state.foreign_toplevel_set_rectangle(id, surface, x, y, width, height)
        }
        Event::WorkspaceCommit(requests) => state.workspace_commit(&requests),
        Event::SecurityContextCommitted(context) => state.security_context_committed(&context),
        Event::GammaControlChanged(id) => state.gamma_control_changed(id),
        Event::OutputPowerModeRequested(id, mode) => state.output_power_mode_requested(id, mode),
        Event::InputMethodPopupCreated(popup) => state.new_popup_surface(popup),
        Event::InputMethodPopupDestroyed(popup) => state.popup_surface_destroyed(popup),
        Event::InputMethodPopupRepositioned(popup) => state.popup_repositioned(popup),
        Event::InputMethodCommitted => state.input_method_committed(),
        Event::InputMethodDeactivated => state.input_method_deactivated(),
        Event::ShortcutsInhibitorToggled(id, active) => {
            state.shortcuts_inhibitor_toggled(id, active)
        }
        Event::TabletToolUpdate(id) => state.tablet_tool_event(id),
        Event::TabletPadUpdate(id) => state.tablet_pad_event(id),
        Event::VirtualKeyboardCreated(id) => state.virtual_keyboard_created(id),
        Event::VirtualPointerCreated(id) => state.virtual_pointer_created(id),
        Event::TransientSeatRequested(id) => state.transient_seat_requested(id),
        Event::OutputConfigurationApplied => {
            // Pop the owned payload staged alongside this marker. FIFO, so the
            // `Vec` popped here is the one `on_output_manager_apply` pushed for
            // this marker (see `Session::applied_heads`). `unwrap_or_default`
            // rather than `unwrap`: this runs under an `extern "C"` frame where
            // a panic aborts, and an empty configuration is harmless.
            let heads = session
                .applied_heads
                .borrow_mut()
                .pop_front()
                .unwrap_or_default();
            state.output_configuration_applied(heads);
        }
        // The `DISPLAY` name is a `String` that cannot ride in the `Copy`/`Eq`
        // `Event`, so it is read back from the live `wlr_xwayland` here (the
        // same shape `OutputConfigurationApplied` uses for its owned payload).
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandReady => {
            let name = session.runtime.xwayland_display_name();
            state.xwayland_ready(name.as_deref());
        }
        #[cfg(wlr_has_xwayland)]
        Event::NewXwaylandSurface(id) => {
            with_xwayland_surface(session, id, |s| state.new_xwayland_surface(s))
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandSurfaceAssociate(id) => {
            with_xwayland_surface(session, id, |s| state.xwayland_surface_associate(s))
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandSurfaceUnassociate(id) => state.xwayland_surface_unassociate(id),
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandSurfaceMapped(id) => {
            with_xwayland_surface(session, id, |s| state.xwayland_surface_mapped(s))
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandSurfaceUnmapped(id) => state.xwayland_surface_unmapped(id),
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandSurfaceDestroyed(id) => state.xwayland_surface_destroyed(id),
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandTitleChanged(id) => {
            with_xwayland_surface(session, id, |s| state.xwayland_title_changed(s))
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandClassChanged(id) => {
            with_xwayland_surface(session, id, |s| state.xwayland_class_changed(s))
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandDecorationsChanged(id) => {
            with_xwayland_surface(session, id, |s| state.xwayland_decorations_changed(s))
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandRequestConfigure(id, geometry) => {
            state.xwayland_request_configure(id, geometry)
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandOverrideRedirectChanged(id, _override_redirect) => {
            with_xwayland_surface(session, id, |s| state.xwayland_override_redirect_changed(s))
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandRequestMove(id) => state.xwayland_request_move(id),
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandRequestResize(id, edges) => state.xwayland_request_resize(id, edges),
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandRequestMaximize(id, maximized) => {
            state.xwayland_request_maximize(id, maximized)
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandRequestFullscreen(id, fullscreen) => {
            state.xwayland_request_fullscreen(id, fullscreen)
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandRequestMinimize(id, minimized) => {
            state.xwayland_request_minimize(id, minimized)
        }
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandRequestActivate(id) => state.xwayland_request_activate(id),
    }
}

/// Borrow the toplevel `id` names, if this runtime still knows of one.
///
/// The table borrow is released before `f` runs: a handler can re-enter
/// wlroots (staging a configure, say), which can fire a signal, which can
/// take the borrow mutably.
///
/// The same obligation `with_output` carries applies here and is worth
/// restating: `f` must not be able to reach anything that frees the toplevel
/// mid-call. `Toplevel` exposes `id`, `title`, `app_id` and `pid`, none of
/// which can; whoever adds a method that can owes this line an answer,
/// because the handle would name freed memory for the rest of `f`.
fn with_toplevel<S>(session: &Session<'_, S>, id: ToplevelId, f: impl FnOnce(&Toplevel<'_>)) {
    let Some(entry) = session.runtime.toplevel_entry(id) else {
        return;
    };
    // SAFETY: an entry is removed by `on_toplevel_destroy`, which wlroots runs
    // before it frees the toplevel, so a present entry names a live one. The
    // handle is created and dropped inside this call, so it cannot outlive
    // the handler `f` passes it to, and `f` cannot drive the loop (the
    // dispatcher's handler flag is set for exactly this window).
    let toplevel = unsafe { Toplevel::from_raw_with_id(entry.raw.as_ptr(), id) };
    f(&toplevel);
}

/// Borrow the popup `id` names, if this runtime still knows of one.
/// Mirrors [`with_toplevel`] exactly, including its obligations on `f`: the
/// table borrow is released before `f` runs (a handler can re-enter wlroots,
/// which can emit a signal, which can take the borrow mutably), and `f` must not
/// reach anything that frees the popup mid-call.
///
/// [`Runtime::popup`] is what releases the borrow — it copies `raw` and `parent`
/// out and drops the guard before building the handle, so this function is a
/// thin wrapper rather than a second implementation of that discipline.
fn with_popup<S>(session: &Session<'_, S>, id: PopupId, f: impl FnOnce(&Popup<'_>)) {
    let Some(popup) = session.runtime.popup(id) else {
        return;
    };
    f(&popup);
}

/// Borrow the generic surface `id` names, if this runtime still knows of one.
///
/// Mirrors [`with_toplevel`] exactly, including its obligations on `f`: the
/// table borrow is released before `f` runs (a handler can re-enter wlroots,
/// which can emit a signal, which can take the borrow mutably), and `f` must
/// not reach anything that frees the surface mid-call.
fn with_surface<S>(session: &Session<'_, S>, id: SurfaceId, f: impl FnOnce(&Surface<'_>)) {
    let Some(entry) = session.runtime.surface_ptr(id) else {
        return;
    };
    // SAFETY: a present entry names a live surface — it is removed before
    // wlroots frees the surface — and the handle is scoped to `f`, which runs
    // with the dispatcher's handler flag set, so it cannot drive the loop.
    let manager = session.runtime.tearing_control_manager();
    let seat = session.runtime.seat_ptr();
    let surface = unsafe { Surface::from_raw_with_id(entry.as_ptr(), id) }
        .with_tearing_manager(manager)
        .with_seat(seat);
    f(&surface);
}

/// Borrow the layer surface `id` names, if this runtime still knows of one.
/// Mirrors [`with_toplevel`] exactly, including its obligations on `f`.
fn with_layer_surface<S>(
    session: &Session<'_, S>,
    id: LayerSurfaceId,
    f: impl FnOnce(&LayerSurface<'_>),
) {
    let Some(raw) = session.runtime.layer_surface_ptr(id) else {
        return;
    };
    // SAFETY: an entry is removed by `on_layer_surface_destroy`, which
    // wlroots runs before it frees the layer surface, so a present entry
    // names a live one. The handle is created and dropped inside this call,
    // exactly as `with_toplevel`'s does.
    let surface = unsafe { LayerSurface::from_raw_with_id(raw.as_ptr(), id) };
    f(&surface);
}

/// Borrow the Xwayland surface `id` names, if this runtime still knows of one.
/// Mirrors [`with_toplevel`] exactly, including its obligations on `f`: the
/// table borrow is released before `f` runs (a handler can re-enter wlroots),
/// and `f` must not reach anything that frees the surface mid-call.
/// [`XwaylandSurface`]'s accessors are all reads through the live surface, none
/// of which can.
#[cfg(wlr_has_xwayland)]
fn with_xwayland_surface<S>(
    session: &Session<'_, S>,
    id: XwaylandSurfaceId,
    f: impl FnOnce(&XwaylandSurface<'_>),
) {
    let Some(raw) = session.runtime.xwayland_surface_ptr(id) else {
        return;
    };
    // SAFETY: an entry is removed by `on_xwayland_surface_destroy`, which
    // wlroots runs before it frees the surface, so a present entry names a live
    // one. The handle is created and dropped inside this call, exactly as
    // `with_toplevel`'s does.
    let surface = unsafe { XwaylandSurface::from_raw_with_id(raw.as_ptr(), id) };
    f(&surface);
}

/// Xwayland's X server is up and its `xwm` is running. This is the earliest
/// point `set_seat` is valid, so the crate asserts its own seat here — bringing
/// up wlroots' clipboard/primary/DND bridge — before telling the handler.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_ready<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `register_toplevel_and_input` into a live
    // `wlr_xwayland.events.ready`, whose `session` is the paired
    // `*const Session<'_, S>`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        // The crate owns the seat wiring: point Xwayland at this runtime's seat
        // so the `xwm` bridges X11 selections/DND to the Wayland seat. Re-entrant
        // safe — `wlr_xwayland_set_seat` is idempotent — and a no-op if no seat
        // was created.
        (*session).runtime.set_xwayland_seat();
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandReady, deliver);
    }
}

/// A new X11 window appeared. Links the per-surface listeners on the
/// `wlr_xwayland_surface`'s own signals, records it, and announces it. The
/// window has no `wlr_surface` yet — that arrives at `associate`, where the
/// scene node and the map/unmap listeners are built.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_new_xwayland_surface<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked into a live `wlr_xwayland.events.new_surface`, whose
    // `session` is the paired `*const Session<'_, S>`. The signal carries a
    // live `*mut wlr_xwayland_surface`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let xsurface = data.cast::<sys::wlr_xwayland_surface>();
        let Some(raw) = NonNull::new(xsurface) else {
            return;
        };
        let runtime = (*session).runtime;
        let id = runtime.next_xwayland_surface_id();

        // Seven listeners on the window's own signals — these exist for the
        // window's whole life (unlike the content surface's map/unmap, added at
        // `associate`). Each carries `id` in its own `BoundKind::Xwayland`, because
        // an X11 window has no id addon to recover identity from and several of
        // these signals emit a null `data`.
        let associate = Registration::link_xwayland(
            &raw mut (*xsurface).events.associate,
            on_xwayland_surface_associate::<S>,
            (*bound).session,
            id,
        );
        let dissociate = Registration::link_xwayland(
            &raw mut (*xsurface).events.dissociate,
            on_xwayland_surface_dissociate::<S>,
            (*bound).session,
            id,
        );
        let destroy = Registration::link_xwayland(
            &raw mut (*xsurface).events.destroy,
            on_xwayland_surface_destroy::<S>,
            (*bound).session,
            id,
        );
        let set_title = Registration::link_xwayland(
            &raw mut (*xsurface).events.set_title,
            on_xwayland_surface_set_title::<S>,
            (*bound).session,
            id,
        );
        let set_class = Registration::link_xwayland(
            &raw mut (*xsurface).events.set_class,
            on_xwayland_surface_set_class::<S>,
            (*bound).session,
            id,
        );
        let set_decorations = Registration::link_xwayland(
            &raw mut (*xsurface).events.set_decorations,
            on_xwayland_surface_set_decorations::<S>,
            (*bound).session,
            id,
        );
        let request_configure = Registration::link_xwayland(
            &raw mut (*xsurface).events.request_configure,
            on_xwayland_surface_request_configure::<S>,
            (*bound).session,
            id,
        );
        let request_move = Registration::link_xwayland(
            &raw mut (*xsurface).events.request_move,
            on_xwayland_surface_request_move::<S>,
            (*bound).session,
            id,
        );
        let request_resize = Registration::link_xwayland(
            &raw mut (*xsurface).events.request_resize,
            on_xwayland_surface_request_resize::<S>,
            (*bound).session,
            id,
        );
        let request_maximize = Registration::link_xwayland(
            &raw mut (*xsurface).events.request_maximize,
            on_xwayland_surface_request_maximize::<S>,
            (*bound).session,
            id,
        );
        let request_fullscreen = Registration::link_xwayland(
            &raw mut (*xsurface).events.request_fullscreen,
            on_xwayland_surface_request_fullscreen::<S>,
            (*bound).session,
            id,
        );
        let request_minimize = Registration::link_xwayland(
            &raw mut (*xsurface).events.request_minimize,
            on_xwayland_surface_request_minimize::<S>,
            (*bound).session,
            id,
        );
        let request_activate = Registration::link_xwayland(
            &raw mut (*xsurface).events.request_activate,
            on_xwayland_surface_request_activate::<S>,
            (*bound).session,
            id,
        );
        let set_override_redirect = Registration::link_xwayland(
            &raw mut (*xsurface).events.set_override_redirect,
            on_xwayland_surface_set_override_redirect::<S>,
            (*bound).session,
            id,
        );
        let map_request = Registration::link_xwayland(
            &raw mut (*xsurface).events.map_request,
            on_xwayland_surface_map_request::<S>,
            (*bound).session,
            id,
        );

        let displaced = (*session).xwayland_surfaces.borrow_mut().insert(
            id,
            XwaylandSurfaceListeners {
                _associate: associate,
                _dissociate: dissociate,
                _destroy: destroy,
                _set_title: set_title,
                _set_class: set_class,
                _set_decorations: set_decorations,
                _request_configure: request_configure,
                _request_move: request_move,
                _request_resize: request_resize,
                _request_maximize: request_maximize,
                _request_fullscreen: request_fullscreen,
                _request_minimize: request_minimize,
                _request_activate: request_activate,
                _set_override_redirect: set_override_redirect,
                _map_request: map_request,
                _map: None,
                _unmap: None,
                _commit: None,
            },
        );
        drop(displaced);

        runtime.record_xwayland_surface(id, raw);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::NewXwaylandSurface(id), deliver);
    }
}

/// A `wlr_surface` was attached to the X11 window. Builds its scene node (a
/// plain subsurface tree — there is no `wlr_scene_xdg_surface_create` for X11)
/// and links the content surface's `map`/`unmap`, which only exist while the
/// surface does.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_associate<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into this window's
    // `events.associate`; identity comes from `BoundKind::Xwayland`, wlroots emits
    // this signal with a null `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let runtime = (*session).runtime;
        let Some(xsurface) = runtime.xwayland_surface_ptr(id) else {
            return;
        };
        let surface = (*xsurface.as_ptr()).surface;
        if surface.is_null() {
            return;
        }

        // Link map/unmap on the content surface. wlroots emits both with a null
        // `data` (as for xdg toplevels), so they too carry `id` in their Bound.
        let map = Registration::link_xwayland(
            &raw mut (*surface).events.map,
            on_xwayland_surface_map::<S>,
            (*bound).session,
            id,
        );
        let unmap = Registration::link_xwayland(
            &raw mut (*surface).events.unmap,
            on_xwayland_surface_unmap::<S>,
            (*bound).session,
            id,
        );
        let commit = Registration::link_xwayland(
            &raw mut (*surface).events.commit,
            on_xwayland_surface_commit::<S>,
            (*bound).session,
            id,
        );
        if let Some(entry) = (*session).xwayland_surfaces.borrow_mut().get_mut(&id) {
            entry._map = Some(map);
            entry._unmap = Some(unmap);
            entry._commit = Some(commit);
        }

        // The generic surface view for the X11 content surface, alongside the
        // map/unmap/commit listeners just linked. Torn down in
        // `on_xwayland_surface_dissociate`, because wlroots detaches the
        // content surface there and this crate's own destroy watch would not
        // see it in time.
        let _ = install_surface_listeners(session, surface);

        // Build the scene node so the surface renders. Parented into the
        // toplevel band (managed-window placement for the spike; override-
        // redirect banding is M3). Skipped when graphics was never initialised,
        // the same shape `on_new_toplevel`/`on_session_lock_new_surface` take —
        // drop the node rather than dereference a null band.
        if let Some(band) = runtime.toplevel_band_ptr() {
            let tree = sys::wlr_scene_subsurface_tree_create(band.as_ptr(), surface);
            if let Some(tree) = NonNull::new(tree) {
                runtime.set_xwayland_surface_tree(id, Some(tree));
            }
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandSurfaceAssociate(id), deliver);

        // Recover a buffer that was committed *before* this association ran.
        // wlroots' xwm maps an xwayland surface only from its `surface.commit`
        // handler (when the surface first has a buffer); it does not map from
        // the associate path itself. But the X11 `WL_SURFACE_ID` message and the
        // Wayland `wl_compositor.create_surface`/first commit travel on separate
        // sockets and can be processed out of order (wlroots documents this race
        // in `xwm_handle_surface_id_message`). When the buffer commit wins that
        // race, the surface already holds a buffer by the time we associate, the
        // map signal has already fired with no listener attached, and — because
        // a static client sends no further commit — the window would otherwise
        // hang unmapped forever. Mirror wlroots' own commit handler here: if the
        // surface is buffered but not yet mapped, map it now so `events.map`
        // fires (into the listener wired just above) exactly as a post-associate
        // commit would have. Under CPU contention this was the cause of the
        // intermittent "the X11 window never entered the model" e2e hangs.
        if !(*surface).mapped && sys::wlr_surface_has_buffer(surface) {
            sys::wlr_surface_map(surface);
        }
    }
}

/// The content surface went away. Drops the map/unmap listeners (unlinking them
/// while the surface is still alive, mid its own destroy emission) and clears
/// the scene-tree pointer — wlroots frees the subsurface tree together with the
/// surface, so this crate never destroys it. The window itself lives on.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_dissociate<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into this window's
    // `events.dissociate` (null `data`); identity from `BoundKind::Xwayland`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        // Drop the map/unmap registrations here, before wlroots frees the
        // content surface — the same "unlink from inside the destroy path,
        // while the object is still alive" discipline the toplevel and lock
        // paths use.
        if let Some(entry) = (*session).xwayland_surfaces.borrow_mut().get_mut(&id) {
            entry._map = None;
            entry._unmap = None;
            entry._commit = None;
        }
        (*session).runtime.set_xwayland_surface_tree(id, None);

        // Tear the generic surface view down here, before wlroots frees the
        // content surface. `xwayland_surface_dissociate` emits this signal
        // *before* it clears `xsurface->surface` (confirmed against the 0.20
        // source), so the pointer is still live and its addon still carries
        // the id — which is why the surface id is recovered from the surface
        // rather than carried in the xwayland entry.
        if let Some(xs) = (*session).runtime.xwayland_surface_ptr(id) {
            let content = (*xs.as_ptr()).surface;
            if !content.is_null()
                && let Some(raw) = find_surface_id(&raw const (*content).addons)
            {
                // The session row gates the teardown: a destroy that already
                // ran through `on_surface_destroy_generic` leaves nothing
                // behind, so this becomes a no-op rather than a second
                // teardown or a duplicate `SurfaceDestroyed`.
                remove_surface(session, SurfaceId(raw));
            }
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandSurfaceUnassociate(id), deliver);
    }
}

/// A pre-map commit on an associated xwayland content surface. Keeps the output
/// frame clock alive across the map handshake — see the `_commit` field's doc.
/// Once the surface is mapped this is a no-op, so it costs a scheduled frame
/// only for the one or two commits before the first buffer arrives.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_xwayland_surface_associate` into the content
    // surface's `events.commit` (null `data`); identity from `BoundKind::Xwayland`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let runtime = (*session).runtime;
        // Only while the surface is still pre-map: a mapped surface already
        // damages the scene, which schedules frames on its own.
        if let Some(xs) = runtime.xwayland_surface_ptr(id) {
            let surface = (*xs.as_ptr()).surface;
            if !surface.is_null() && !(*surface).mapped {
                runtime.schedule_frame_all();
            }
        }
    }
}

/// The associated surface committed a buffer and should be displayed.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_map<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_xwayland_surface_associate` into the content
    // surface's `events.map` (null `data`); identity from `BoundKind::Xwayland`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandSurfaceMapped(id), deliver);
    }
}

/// The associated surface's buffer went away; hide it. Not destruction.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_unmap<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as `on_xwayland_surface_map`, for `events.unmap`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandSurfaceUnmapped(id), deliver);
    }
}

/// The X11 window is about to be freed. Forget it *now*, whatever the handler
/// does — dropping the `Session` entry unlinks every per-surface registration
/// (they are still linked into live signals during this emission), and clearing
/// the runtime entry means a deferred event resolving this id misses rather than
/// naming freed memory.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into this window's
    // `events.destroy`; the window is still live for this emission. Identity
    // from `BoundKind::Xwayland`. `wl_signal_emit_mutable` has advanced past the
    // firing listener before calling us, which is what makes dropping this
    // entry — one of whose registrations owns this very `Bound` — sound;
    // `bound` is dangling from here on and is not touched again.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };

        (*session).runtime.forget_xwayland_surface(id);
        let listeners = (*session).xwayland_surfaces.borrow_mut().remove(&id);
        drop(listeners);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandSurfaceDestroyed(id), deliver);
    }
}

/// The window's title changed.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_set_title<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.set_title`;
    // identity from `BoundKind::Xwayland`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandTitleChanged(id), deliver);
    }
}

/// The window's `WM_CLASS` changed.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_set_class<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.set_class`;
    // identity from `BoundKind::Xwayland`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandClassChanged(id), deliver);
    }
}

/// The window's `_MOTIF_WM_HINTS` were read.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_set_decorations<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.set_decorations`;
    // identity from `BoundKind::Xwayland`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandDecorationsChanged(id), deliver);
    }
}

/// The X11 client asked to move/resize itself. The requested geometry rides in
/// the event, read at emission time so a deferred delivery still reports it.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_request_configure<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into
    // `events.request_configure`; identity from `BoundKind::Xwayland`. The signal
    // carries a live `*mut wlr_xwayland_surface_configure_event` for the
    // duration of the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let ev = data.cast::<sys::wlr_xwayland_surface_configure_event>();
        if ev.is_null() {
            return;
        }
        let geometry = Box2D::new(
            (*ev).x as i32,
            (*ev).y as i32,
            (*ev).width as i32,
            (*ev).height as i32,
        );
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::XwaylandRequestConfigure(id, geometry),
            deliver,
        );
    }
}

/// The X11 client asked to begin an interactive move (`_NET_WM_MOVERESIZE`).
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_request_move<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.request_move`;
    // identity from `BoundKind::Xwayland`. The move event carries only the surface,
    // which the id already names.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandRequestMove(id), deliver);
    }
}

/// The X11 client asked to begin an interactive resize. The dragged edges ride
/// in the event, read at emission time.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_request_resize<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.request_resize`;
    // identity from `BoundKind::Xwayland`. `data` is a live
    // `wlr_xwayland_resize_event` for the duration of the emission; its `edges`
    // is a `wlr_edges` bitmask with the same bit assignments as xdg-shell's.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let ev = data.cast::<sys::wlr_xwayland_resize_event>();
        let edges = if ev.is_null() {
            crate::Edges::default()
        } else {
            crate::Edges::from_xdg((*ev).edges)
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandRequestResize(id, edges), deliver);
    }
}

/// The X11 client asked to (un)maximize itself. The requested state is read
/// from the window's `maximized_horz`/`maximized_vert` fields, which wlroots
/// has already updated by the time this fires.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_request_maximize<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.request_maximize`;
    // identity from `BoundKind::Xwayland`. The window is live, so reading its
    // maximized flags is sound.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let Some(xsurface) = (*session).runtime.xwayland_surface_ptr(id) else {
            return;
        };
        // The WM maximizes on both axes together; treat "either axis set" as
        // the requested-maximized state, mirroring how
        // `Runtime::set_xwayland_surface_maximized` sets both.
        let maximized = (*xsurface.as_ptr()).maximized_horz || (*xsurface.as_ptr()).maximized_vert;
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::XwaylandRequestMaximize(id, maximized),
            deliver,
        );
    }
}

/// The X11 client asked to enter or leave fullscreen. The requested state is
/// read from the window's `fullscreen` field.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_request_fullscreen<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into
    // `events.request_fullscreen`; identity from `BoundKind::Xwayland`. The window
    // is live, so reading its `fullscreen` field is sound.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let Some(xsurface) = (*session).runtime.xwayland_surface_ptr(id) else {
            return;
        };
        let fullscreen = (*xsurface.as_ptr()).fullscreen;
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::XwaylandRequestFullscreen(id, fullscreen),
            deliver,
        );
    }
}

/// The X11 client asked to (un)minimize itself. The requested state rides in
/// the `wlr_xwayland_minimize_event`.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_request_minimize<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.request_minimize`;
    // identity from `BoundKind::Xwayland`. `data` is a live
    // `wlr_xwayland_minimize_event` for the duration of the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let ev = data.cast::<sys::wlr_xwayland_minimize_event>();
        // A null event is treated as "minimize" — the request happened, and the
        // only field it carries is the direction; defaulting to hide is the
        // safe reading if wlroots ever emits it without a payload.
        let minimized = ev.is_null() || (*ev).minimize;
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::XwaylandRequestMinimize(id, minimized),
            deliver,
        );
    }
}

/// The X11 client asked to be activated (`_NET_ACTIVE_WINDOW`).
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_request_activate<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.request_activate`;
    // identity from `BoundKind::Xwayland`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::XwaylandRequestActivate(id), deliver);
    }
}

/// The X11 client asked for the window to be mapped, which wlroots has done once
/// this returns. The state asked for with it would be lost by then: see
/// `xwm_state`.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_map_request<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into `events.map_request`;
    // identity from `BoundKind::Xwayland`. The window is live, and so is the
    // Xwayland that it is of.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let runtime = (*session).runtime;
        let (Some(xwayland), Some(xsurface)) =
            (runtime.xwayland_ptr(), runtime.xwayland_surface_ptr(id))
        else {
            return;
        };
        crate::xwm_state::adopt_requested_state(xwayland, xsurface);
    }
}

/// The window flipped its override-redirect flag at runtime. The new value is
/// read from the window at emission time.
#[cfg(wlr_has_xwayland)]
unsafe extern "C" fn on_xwayland_surface_set_override_redirect<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_xwayland_surface` into
    // `events.set_override_redirect`; identity from `BoundKind::Xwayland`. The
    // window is live, so reading its `override_redirect` field is sound.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Xwayland(id) = (*bound).kind else {
            return;
        };
        let Some(xsurface) = (*session).runtime.xwayland_surface_ptr(id) else {
            return;
        };
        let override_redirect = (*xsurface.as_ptr()).override_redirect;
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::XwaylandOverrideRedirectChanged(id, override_redirect),
            deliver,
        );
    }
}

/// # Safety
///
/// `listener` must be a listener currently linked into a signal's list, and the
/// list's other members must still be live.
pub(crate) unsafe fn remove_listener(listener: *mut sys::wl_listener) {
    use sys::wayland_sys::ffi_dispatch;
    // `wl_list_remove` is not re-exported by wlr-sys; it lives in wayland-sys
    // and must go through `ffi_dispatch!` so this works whether or not
    // wayland-sys was built with its `dlopen` feature.
    //
    // `allow`, not `expect`: this glob is unused only under the `dlopen`
    // expansion of `ffi_dispatch!`, which calls through a function-pointer
    // table instead of the bare name this import brings into scope. See the
    // identical comment on `Display::new` for the full explanation.
    #[allow(unused_imports)]
    use sys::wayland_sys::server::*;

    // SAFETY: caller guarantees the listener is linked and its neighbours live.
    unsafe {
        ffi_dispatch!(
            sys::wayland_sys::server::wayland_server_handle(),
            wl_list_remove,
            &raw mut (*listener).link
        );
    }
}

/// # Safety
///
/// `l` must be the `listener` field of a live [`Bound`].
unsafe fn bound_of(l: *mut sys::wl_listener) -> *mut Bound {
    // `Bound` is `#[repr(C)]` with `listener` first, so the offset is zero and
    // this is the `container_of` pattern with nothing to subtract. The `const _`
    // assertion next to the struct pins the field order.
    l.cast::<Bound>()
}

/// What [`Registration::link_bare`] was given as `session` for this listener.
///
/// # Safety
///
/// As for [`bound_of`].
pub(crate) unsafe fn context_of(l: *mut sys::wl_listener) -> *const () {
    // SAFETY: forwarded.
    unsafe { (*bound_of(l)).session }
}

/// The type-erased `session` pointer a [`Registration`] was linked with.
///
/// The counterpart of [`bound_of`] for callbacks installed with
/// [`Registration::link_watched`], which pass an arbitrary context pointer
/// rather than a [`BoundKind`] identity.
///
/// # Safety
///
/// `l` must be a listener created by a `Registration`, and the returned pointer
/// is the `session` that registration was built with — valid only as long as
/// the caller's contract for that registration holds.
pub(crate) unsafe fn bound_session(l: *mut sys::wl_listener) -> *const () {
    // SAFETY: the caller guarantees `l` is a `Registration` listener, so
    // `bound_of` recovers its live `Bound`.
    unsafe { (*bound_of(l)).session }
}

/// Give the object owning `set` an identity, reusing one already attached.
///
/// Unlike [`attach_id`] this is idempotent, and that is deliberate rather than
/// incidental. `attach_id` asserts that no id addon is present; this function's
/// only callers are `extern "C"` callbacks, where a panic aborts the process
/// (defined behaviour since Rust 1.81, not UB — but an abort out of a
/// compositor's event loop all the same). Reusing the existing id is also the
/// semantically correct answer: an id is meant to be stable for the object's
/// whole life, so "already has one" is a satisfied postcondition, not a fault.
///
/// Returns the bare `u64` rather than a typed id, so both [`OutputId`] and
/// [`crate::ToplevelId`] can share one implementation instead of each having
/// its own copy of this logic.
///
/// # Safety
///
/// `set` must point at an initialised `wlr_addon_set` belonging to a live
/// object.
unsafe fn ensure_id_raw(set: *mut sys::wlr_addon_set) -> u64 {
    // SAFETY: the caller's guarantee is exactly what both calls below require.
    // `attach_id`'s additional precondition — that no id addon is attached yet
    // — is discharged by the `find_id` check immediately preceding it, and
    // nothing can attach one in between: wlroots' event loop, and therefore
    // every caller of this function, is single-threaded.
    //
    // `attach_id` re-walks the addon list itself, via its own `assert!`
    // (deliberately not `debug_assert!`, since it is a safety net on a
    // `pub(crate)` unsafe fn, not merely a debugging aid), so the `None` arm
    // below costs two walks rather than one. Left as-is rather than factored
    // into an unchecked variant: this is the object-announcement path, not
    // the frame path, so the cost is small and bounded by object count, and
    // it is not worth a second entry point to `attach_id` for it.
    unsafe {
        match find_id(set.cast_const()) {
            Some(id) => id,
            None => attach_id(set),
        }
    }
}

/// The GPU backing the runtime's renderer was lost.
///
/// Routed like any other event rather than acted on here: what comes next is
/// the consumer's to decide, and telling them has to go through the dispatcher
/// for the usual reason (a handler may already be on the stack).
unsafe extern "C" fn on_renderer_lost<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener
    // `Runtime::watch_renderer` linked into the runtime renderer's
    // `events.lost`, which is the `listener` field of a live `Bound` whose
    // `session` was paired with this very instantiation — same `S` — and is
    // valid for as long as that registration exists. `data` carries the
    // renderer, and is deliberately not read: the event names no object, so
    // there is nothing that could dangle by the time it is delivered.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let deliver = (*session).deliver;
        let runtime = (*session).runtime;
        runtime.inner.renderer_is_lost.set(true);
        (*session)
            .dispatcher
            .emit(&*session, Event::RendererLost, deliver);
    }
}

/// The signal this listener was linked into fired; record that and nothing else.
///
/// The counterpart to [`on_owner_destroy`] for signals that do not mean "the
/// object is going away" — `wlr_renderer.events.lost` is the one this exists
/// for. See [`Registration::link_flag`].
unsafe extern "C" fn on_set_flag(l: *mut sys::wl_listener, _data: *mut std::ffi::c_void) {
    // SAFETY: wlroots invokes this only for a listener `link_flag` created,
    // which is the `listener` field of a live `Bound` whose `flag` the caller
    // guaranteed outlives the registration.
    //
    // Nothing here can unwind: a `Cell<bool>` write has no failure mode and
    // calls no user code, which matters because this is an `extern "C"` frame.
    unsafe {
        let bound = bound_of(l);
        (*(*bound).flag).set(true);
    }
}

/// The backend, or another object, is about to free itself, and its signals with it.
unsafe extern "C" fn on_owner_destroy(l: *mut sys::wl_listener, _data: *mut std::ffi::c_void) {
    // SAFETY: wlroots invokes this only for a listener that `Backend::autocreate`
    // or `Registration::link_to_owner` linked into `events.destroy`, which is
    // the `listener` field of a live `Bound` whose `alive` flag outlives it. Its
    // `session` is null or a listener that is still linked: it leaves its signal
    // only here, or when it is dropped, together with this one.
    //
    // Unlinking here is what wlroots asserts afterwards; see
    // `on_owned_object_destroy`, which also says why it is sound and happens
    // once.
    unsafe {
        let bound = bound_of(l);
        (*(*bound).alive).set(false);
        let other = (*bound).session.cast_mut().cast::<sys::wl_listener>();
        if !other.is_null() {
            remove_listener(other);
        }
        remove_listener(l);
    }
}

/// The object owning a signal linked with [`Registration::link_owner_destroy`]
/// is about to free itself.
unsafe extern "C" fn on_owned_object_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for a listener `link_owner_destroy`
    // created, which is the `listener` field of a live `Bound` whose `alive`
    // flag the caller guaranteed outlives the registration. Only a
    // `Cell<bool>` write and an intrusive-list unlink, neither of which can
    // unwind out of this `extern "C"` frame.
    //
    // The unlink is load-bearing: wlroots' own destroy paths assert the signal
    // is empty afterwards (`wlr_xdg_activation_token_v1_destroy` does), and
    // this callback runs from inside that destroy's own emission, so the
    // listener must remove itself before returning. `Registration::drop` later
    // reads the flag set here and skips its own unlink, so this happens once.
    unsafe {
        let bound = bound_of(l);
        (*(*bound).alive).set(false);
        remove_listener(l);
    }
}

unsafe extern "C" fn on_new_output<S: OutputHandler>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener `Backend::run` linked
    // into `events.new_output`, which is the `listener` field of a live `Bound`
    // whose `session` was paired with this very instantiation — same `S` — and
    // is valid for as long as that registration exists. The `new_output` signal
    // carries a `*mut wlr_output`, so the cast of `data` matches what wlroots
    // documents it to pass, and the output is live and fully initialised at the
    // point wlroots announces it — including its addon set and its own signals.
    // The two registrations below name that output's signals and are dropped
    // while it is still alive (in `on_output_destroy`, or with the session at
    // the end of `run`), which is what lets them pass a null liveness flag.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let output = data.cast::<sys::wlr_output>();
        if output.is_null() {
            return;
        }

        // Give the output an identity before anyone can ask for one.
        let id = OutputId(ensure_id_raw(&raw mut (*output).addons));

        // `(*bound).session` is forwarded verbatim rather than re-derived, so
        // these two callbacks are instantiated at the `S` that pointer already
        // belongs to — the pairing `Bound::session` documents.
        let frame = Registration::link_output(
            &raw mut (*output).events.frame,
            on_frame::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let destroy = Registration::link_output(
            &raw mut (*output).events.destroy,
            on_output_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        // Commit, damage, precommit, bind, and request-state observations.
        // Same per-output shape as frame/destroy above: linked before the
        // handler is told, unlinked by entry removal. Damage snapshots into
        // the entry slot (see `OutputEntry::pending_damage`); the rest copy
        // their scalars at emission, because the signal payloads die with
        // the emission while delivery may run later.
        let commit = Registration::link_output(
            &raw mut (*output).events.commit,
            on_output_commit::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let damage = Registration::link_output(
            &raw mut (*output).events.damage,
            on_output_damage::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let precommit = Registration::link_output(
            &raw mut (*output).events.precommit,
            on_output_precommit::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let bind = Registration::link_output(
            &raw mut (*output).events.bind,
            on_output_bind::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let request_state = Registration::link_output(
            &raw mut (*output).events.request_state,
            on_output_request_state::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );

        // Registered before the handler is told, so that a handler asking about
        // this output — or anything deferred behind it — can resolve the id.
        // The borrow ends with the statement, before any handler runs.
        //
        // Any displaced entry is bound and dropped *after* that statement, so
        // its two `Registration::drop`s run with the `RefMut` released. They
        // only call `wl_list_remove` today, so it would be harmless either way;
        // binding it keeps the ordering true for a future `Drop` that touches
        // the registry, which would otherwise panic on a double borrow inside
        // an `extern "C"` frame — that is, abort.
        let displaced = (*session).outputs.borrow_mut().insert(
            id,
            OutputEntry {
                raw: output,
                _frame: frame,
                _destroy: destroy,
                _commit: commit,
                _damage: damage,
                _precommit: precommit,
                _bind: bind,
                _request_state: request_state,
                pending_damage: RefCell::new(None),
            },
        );
        drop(displaced);

        // Recorded in `Runtime`'s own table too, alongside the session-local
        // listeners above: `output_layout_box`/`set_output_position` are
        // called through a `Runtime` clone, which cannot reach `session`.
        // Before the handler is told, mirroring `record_toplevel`'s own
        // ordering, for the same reason (see that call site's comment).
        if let Some(raw) = NonNull::new(output) {
            let runtime = (*session).runtime;
            runtime.record_output(id, raw);
            watch_output(runtime, raw);
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::NewOutput(id), deliver);
    }
}

unsafe extern "C" fn on_frame<S: OutputHandler>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener `on_new_output` linked
    // into an output's `events.frame`, which is the `listener` field of a live
    // `Bound` — live because the registration owning it is removed from the
    // session's registry, and so unlinked from this signal, before the output
    // is freed. Its `session` is the same erased `*const Session<S>` that
    // `on_new_output::<S>` was itself paired with.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        // Cannot be `None`: `on_new_output` is the only site that installs this
        // callback and it always supplies an id. Handled rather than unwrapped
        // because this is an `extern "C"` frame, where a panic aborts.
        let BoundKind::Output(id) = (*bound).kind else {
            return;
        };

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::OutputFrame(id), deliver);
    }
}

/// Read the committed mask out of a commit-family event state pointer.
/// Null (never observed, but this runs in an `extern "C"` frame where a
/// panic aborts) maps to "no event" — the caller skips the emit, consistent
/// with the damage path's skip-on-empty rule — rather than a dereference.
unsafe fn committed_of(state: *const sys::wlr_output_state) -> Option<CommittedFields> {
    if state.is_null() {
        // Never observed, and the caller drops the event either way — release
        // builds stay silent here rather than panicking out of an `extern "C"`
        // frame, where a panic aborts the process.
        debug_assert!(false, "commit-family event with null state");
        return None;
    }
    // SAFETY: non-null, and the signal guarantees the state is live for the
    // emission; only the `committed` mask is read, nothing retained.
    Some(CommittedFields::from_bits(unsafe { (*state).committed }))
}

/// Resolve an output-signal listener's routing: the session plus the id the
/// listener was linked with. Every `on_output_*` callback starts here; the
/// per-signal payload work stays in the callback, so the shared shape (and
/// the emit discipline) has one home while the wlroots struct reads stay
/// next to the signal they belong to.
///
/// Returns `None` when routing is impossible (listener unlinked mid-flight),
/// in which case the caller returns without emitting.
unsafe fn output_event_target<'r, S>(
    l: *mut sys::wl_listener,
) -> Option<(*const Session<'r, S>, OutputId)> {
    // SAFETY: wlroots invokes the callback only for the listener linked into
    // an output's signal set, which is the `listener` field of a live
    // `Bound` — live because the registration owning it is removed from the
    // session's registry, and so unlinked from the signal, before the output
    // is freed. Same lifetime argument as `on_frame`.
    unsafe {
        // wlroots always passes a valid listener; this is hardening so a
        // spurious null degrades to a dropped event instead of an abort in
        // an extern C frame.
        if l.is_null() {
            return None;
        }
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Output(id) = (*bound).kind else {
            return None;
        };
        Some((session, id))
    }
}

/// An output state committed: snapshot the mask + timestamp, then emit.
/// The state's pointer dies with the emission while delivery may run later,
/// so nothing but owned scalars crosses.
unsafe extern "C" fn on_output_commit<S: OutputHandler>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: `output_event_target` establishes the listener lifetime; the
    // signal guarantees a live `wlr_output_event_commit` for the emission,
    // and only its `state` pointer value (re-null-checked in
    // `committed_of`) and inline `when` are read.
    unsafe {
        let Some((session, id)) = output_event_target::<S>(l) else {
            return;
        };
        let event = data.cast::<sys::wlr_output_event_commit>();
        if event.is_null() || (*event).output.is_null() {
            return;
        }
        let Some(fields) = committed_of((*event).state) else {
            return;
        };
        let when = crate::scene::duration_of(&(*event).when);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::OutputCommitted(id, fields, when), deliver);
    }
}

/// An output was damaged: union the region into the entry slot, then emit
/// only if the snapshot landed. The union (not replace) is load-bearing —
/// two damages queuing behind a running handler must repaint both.
unsafe extern "C" fn on_output_damage<S: OutputHandler>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: `output_event_target` establishes the listener lifetime; the
    // signal guarantees a live `wlr_output_event_damage` for the emission.
    // The region is copied out synchronously (`to_owned` retains nothing),
    // and only the owned copy crosses into `accumulate_damage`.
    unsafe {
        let Some((session, id)) = output_event_target::<S>(l) else {
            return;
        };
        let event = data.cast::<sys::wlr_output_event_damage>();
        if event.is_null() || (*event).output.is_null() || (*event).damage.is_null() {
            return;
        }
        // SAFETY: non-null (checked above), and the signal guarantees the
        // damage region is live for the emission.
        let snapshot = crate::RegionRef::from_raw((*event).damage.cast_mut()).to_owned();
        if !accumulate_damage(&*session, id, snapshot) {
            return;
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::OutputDamaged(id), deliver);
    }
}

/// An output state is about to commit: same snapshot rationale as
/// [`on_output_commit`](on_output_commit), staged rather than applied.
unsafe extern "C" fn on_output_precommit<S: OutputHandler>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: `output_event_target` establishes the listener lifetime; the
    // signal guarantees a live `wlr_output_event_precommit` for the
    // emission, and only its `state` pointer value and inline `when` are
    // read.
    unsafe {
        let Some((session, id)) = output_event_target::<S>(l) else {
            return;
        };
        let event = data.cast::<sys::wlr_output_event_precommit>();
        if event.is_null() || (*event).output.is_null() {
            return;
        }
        let Some(fields) = committed_of((*event).state) else {
            return;
        };
        let when = crate::scene::duration_of(&(*event).when);

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::OutputPrecommitted(id, fields, when),
            deliver,
        );
    }
}

/// A client bound the output global: notification only, no payload to
/// snapshot — the resource has no wrapper and the bind already happened.
unsafe extern "C" fn on_output_bind<S: OutputHandler>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: `output_event_target` establishes the listener lifetime; the
    // signal guarantees a live `wlr_output_event_bind` for the emission.
    // The event's resource pointer is deliberately never read.
    unsafe {
        let Some((session, id)) = output_event_target::<S>(l) else {
            return;
        };
        let event = data.cast::<sys::wlr_output_event_bind>();
        if event.is_null() || (*event).output.is_null() {
            return;
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::OutputBound(id), deliver);
    }
}

/// A client requested an output state change: snapshot what was asked for.
/// Applying it stays the compositor's decision, made with its own commit.
unsafe extern "C" fn on_output_request_state<S: OutputHandler>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: `output_event_target` establishes the listener lifetime; the
    // signal guarantees a live `wlr_output_event_request_state` for the
    // emission, and only its `state` pointer value (re-null-checked in
    // `committed_of`) is read.
    unsafe {
        let Some((session, id)) = output_event_target::<S>(l) else {
            return;
        };
        let event = data.cast::<sys::wlr_output_event_request_state>();
        if event.is_null() || (*event).output.is_null() {
            return;
        }
        let Some(fields) = committed_of((*event).state) else {
            return;
        };

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::OutputStateRequested(id, fields), deliver);
    }
}

/// An output is about to be freed. Forget it *now*, whatever the handler does.
unsafe extern "C" fn on_output_destroy<S: OutputHandler>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_frame` — wlroots invokes this only for the listener
    // `on_new_output` linked into this output's `events.destroy`, and the
    // output is still alive for the duration of the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Output(id) = (*bound).kind else {
            return;
        };

        // Both values this frame still needs have been copied out of `*bound`
        // above, because the next statement frees it: removing the entry drops
        // its two registrations, one of which owns this very `Bound`. Unlinking
        // the currently-firing listener is what `wl_signal_emit_mutable`
        // exists to tolerate — it advances its cursor past this listener before
        // calling us — so the emission walking the rest of the list is
        // unaffected. `bound` is dangling from here on and is not touched again.
        //
        // This happens before the event is emitted rather than in `deliver`,
        // and that ordering is the whole soundness argument for deferral: an
        // `OutputDestroyed` arriving while a handler is already running gets
        // queued, and wlroots frees the output long before the queue drains. If
        // the entry were removed at delivery time, any event queued behind it
        // — including this output's own `NewOutput` — would resolve the id to a
        // freed output. Removing it here means the lookup simply misses.
        let entry = (*session).outputs.borrow_mut().remove(&id);
        drop(entry);
        // Mirrors the removal above, in `Runtime`'s own table — see
        // `record_output`'s call site for why both exist.
        (*session).runtime.forget_output(id);
        // The cursor may have been mapped to this output: drop the recorded
        // mapping so `CursorState.mapped_output` never names a dead output.
        (*session).runtime.clear_cursor_mapping_for_output(id);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::OutputDestroyed(id), deliver);
    }
}

/// A client created a toplevel. Give it an id and a scene tree before anyone
/// is told about it.
/// Honors a client's request to own the clipboard selection. wlroots emits
/// this only with a valid client grant serial, so accepting it as delivered
/// (calling `wlr_seat_set_selection` with the event's own source and serial)
/// is the standard, correct compositor behavior — the same thing tinywl and
/// sway do. A request the client is not entitled to make never reaches here.
unsafe extern "C" fn on_request_set_selection<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_seat.events.request_set_selection`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_seat_request_set_selection_event`; its
    // `source`/`serial` are copied straight back into `wlr_seat_set_selection`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_seat_request_set_selection_event>();
        if let Some(seat) = (*session).runtime.seat_ptr() {
            sys::wlr_seat_set_selection(seat.as_ptr(), (*event).source, (*event).serial);
        }
    }
}

/// Honors a client's request to own the primary (middle-click) selection.
/// Same reasoning as [`on_request_set_selection`].
unsafe extern "C" fn on_request_set_primary_selection<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_request_set_selection`, but the signal is
    // `wlr_seat.events.request_set_primary_selection` carrying a live
    // `*mut wlr_seat_request_set_primary_selection_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_seat_request_set_primary_selection_event>();
        if let Some(seat) = (*session).runtime.seat_ptr() {
            sys::wlr_seat_set_primary_selection(seat.as_ptr(), (*event).source, (*event).serial);
        }
    }
}

/// A grab on touch began: a popup's, which has begun the other two already, or
/// a drag's.
unsafe extern "C" fn on_touch_grab_begin<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked into this runtime's own seat's `events.touch_grab_begin`,
    // whose `session` is the `*const Session<'_, S>` paired with this
    // instantiation, and whose data is the grab.
    unsafe {
        let session = (*bound_of(l)).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        runtime.popup_grab_began(data.cast::<sys::wlr_seat_touch_grab>());
    }
}

/// A grab on the keyboard is over: a popup chain's, or a drag's that had taken
/// it from one.
unsafe extern "C" fn on_keyboard_grab_end<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked into this runtime's own seat's `events.keyboard_grab_end`,
    // whose `session` is the `*const Session<'_, S>` paired with this
    // instantiation.
    unsafe {
        let session = (*bound_of(l)).session.cast::<Session<'_, S>>();
        (*session).runtime.popup_grab_ended();
        let runtime = (*session).runtime;
        runtime.inner.grab_end_due.set(true);
    }
}

/// A grab on the pointer is over: a popup chain's, or a drag's.
unsafe extern "C" fn on_pointer_grab_end<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as in `on_keyboard_grab_end`, for `events.pointer_grab_end`.
    unsafe {
        let session = (*bound_of(l)).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        runtime.inner.grab_end_due.set(true);
    }
}

/// Do what was put off until no wlroots call is on the stack, and send the
/// clients what there is for them, until nothing is left of either.
///
/// That can call handlers and lose clients, which makes for more: a handler may
/// leave something to do, and a client goes with its grabs and surfaces. So this
/// goes on until a round has neither.
fn settle<S>(session: &Session<'_, S>, display: Option<&Display>) {
    let runtime = session.runtime;
    // Once, or a renderer that is lost whenever it draws would keep the clients
    // waiting for as long as the handler makes another. That one is for the next
    // call, which comes without blocking, as it does whenever a handler ran.
    switch_renderer(session);
    loop {
        let delivered = session.dispatcher.delivered();
        runtime.end_finished_popup_grab();
        // Every callback that this turn's dispatch could have invoked,
        // including any `FdHandler::fd_ready` that called `Runtime::remove_fd`
        // on itself or another source, has returned by now, so no `BorrowedFd`
        // handed out during this turn can still be alive. This is the point
        // `Runtime::remove_fd`'s deferred-close doc promises a close will
        // actually happen by.
        runtime.drain_pending_closes();
        // Same point, same reason: a foreign-toplevel handle dropped from
        // inside a handler deferred its wlroots destroy until the request
        // signal emitting it had finished. See
        // `RuntimeInner::pending_foreign_toplevel_destroys`.
        runtime.drain_pending_foreign_toplevel_destroys();
        deliver_grab_end(session);
        // libwayland does this itself just before it waits, with no regard to
        // what comes of it. wlroots asks for frames this way, and reports some
        // as presented. All of the above can add to it.
        if let Some(display) = display {
            display.event_loop().dispatch_idle();
        }
        deliver_lock_presented(session);
        // Last, so that all of the above is sent.
        let lost = display.is_some_and(Display::flush_and_count_losses);
        if !lost && session.dispatcher.delivered() == delivered {
            return;
        }
    }
}

/// Put a renderer to use that a handler asked for, and tell the handler.
fn switch_renderer<S>(session: &Session<'_, S>) {
    // As a handler frame: the switch emits signals from the middle of its walks,
    // and a handler that destroyed an output or a node then would free what they
    // go on to. What they cause is delivered after `RendererReplaced`.
    //
    // SAFETY: `settle` runs between the turns of the loop, when no handler is
    // running and no wlroots call is on the stack.
    let replaced = session
        .dispatcher
        .in_handler_frame(|| unsafe { session.runtime.apply_pending_renderer() });
    let Some(kind) = replaced else {
        return;
    };
    let deliver = session.deliver;
    // SAFETY: `session` outlives the call, and no handler is running.
    unsafe {
        let event = Event::RendererReplaced(kind);
        session.dispatcher.emit(session, event, deliver);
    }
}

/// Tell the handler that a grab ended in this turn of the loop, if one did and
/// there is no other now.
///
/// Not from the signals: wlroots goes on with the grab and its popups after
/// those, and a handler that closes the last popup frees the grab.
fn deliver_grab_end<S>(session: &Session<'_, S>) {
    let runtime = session.runtime;
    if !runtime.inner.grab_end_due.take() || runtime.seat_has_explicit_grab() {
        return;
    }
    let deliver = session.deliver;
    // SAFETY: `session` outlives the call, and no handler is running.
    unsafe { session.dispatcher.emit(session, Event::GrabEnded, deliver) };
}

/// Tell the handler whether the session lock is on every screen, if that is news
/// to it.
///
/// Not as it changes: the runtime's own watches hear of that, which know of no
/// run.
fn deliver_lock_presented<S>(session: &Session<'_, S>) {
    let runtime = session.runtime;
    let presented = runtime.session_lock_is_presented();
    if runtime.inner.told_presented.replace(presented) == presented {
        return;
    }
    let deliver = session.deliver;
    let event = Event::SessionLockPresented(presented);
    // SAFETY: `session` outlives the call, and no handler is running.
    unsafe { session.dispatcher.emit(session, event, deliver) };
}

/// Honors a client's request to start a drag-and-drop operation. wlroots
/// hands this listener a `wlr_drag` already built (by
/// `wlr_data_device_manager`/`wlr_primary_selection`) but not yet armed; the
/// grab only takes effect — and the seat only enters its drag state machine —
/// once one of `wlr_seat_start_pointer_drag`/`wlr_seat_start_touch_drag` is
/// called below. Validating the serial first is the security gate: a serial
/// that does not match a live pointer or touch grab on `event.origin` means
/// the client is not entitled to start this drag (it is stale, forged, or
/// belongs to a different surface), so neither branch fires and the drag
/// never starts. A later negative test pins this — do not weaken it.
unsafe extern "C" fn on_request_start_drag<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_seat.events.request_start_drag`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_seat_request_start_drag_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_seat_request_start_drag_event>();
        // A drag would keep the keys and the pointer from the lock screen.
        if (*session).runtime.is_session_locked() {
            refuse_drag((*event).drag);
            return;
        }
        let Some(seat) = (*session).runtime.seat_ptr() else {
            refuse_drag((*event).drag);
            return;
        };
        let seat = seat.as_ptr();
        // Pointer drag if the serial is a valid pointer grant.
        if sys::wlr_seat_validate_pointer_grab_serial(seat, (*event).origin, (*event).serial) {
            sys::wlr_seat_start_pointer_drag(seat, (*event).drag, (*event).serial);
            return;
        }
        // Otherwise try touch.
        let mut point: *mut sys::wlr_touch_point = std::ptr::null_mut();
        if sys::wlr_seat_validate_touch_grab_serial(
            seat,
            (*event).origin,
            (*event).serial,
            &raw mut point,
        ) {
            sys::wlr_seat_start_touch_drag(seat, (*event).drag, (*event).serial, point);
            return;
        }
        // Neither grab validated: the serial is invalid, so the drag never
        // starts. This is not an error.
        refuse_drag((*event).drag);
    }
}

/// End a drag that was asked for and is not to start, and free it.
///
/// Destroying its source does so, and tells the client, which waits for the
/// end. A client may leave the source out, for a drag within itself; then
/// nothing else would ever free the drag. The cancel of its grab does no more
/// than that, as the grab is on no seat: wlroots ends grabs only for a drag that
/// was started.
///
/// # Safety
///
/// `drag` must be live and not started, and is freed.
unsafe fn refuse_drag(drag: *mut sys::wlr_drag) {
    // SAFETY: by the contract. `wlr_drag_create` sets the grab's interface, and
    // its `data` to the drag.
    unsafe {
        let source = (*drag).source;
        if !source.is_null() {
            sys::wlr_data_source_destroy(source);
            return;
        }
        let grab = &raw mut (*drag).keyboard_grab;
        if let Some(cancel) = (*(*grab).interface).cancel {
            cancel(grab);
        }
    }
}

/// A drag started (via [`on_request_start_drag`] above, once wlroots' own
/// validation and `wlr_seat_start_*_drag` armed it). Parents the drag's icon
/// — if it has one; not every drag carries a visible icon — into the overlay
/// scene band so it renders above every toplevel and layer surface for the
/// duration of the drag, and records the tree in
/// [`RuntimeInner::drag_icon_tree`] so [`Runtime::drag_icon_position`] can
/// observe it.
///
/// An earlier revision of this doc claimed the scene node
/// `wlr_scene_drag_icon_create` returns self-tracks the pointer/touch
/// position via its own motion listeners. That was wrong — verified against
/// wlroots 0.20.2's own C source, `wlr_scene_drag_icon`'s only reposition
/// listener fires on the icon surface's own buffer-commit deltas, never on
/// cursor motion, so left alone the icon renders once at `(0, 0)` and never
/// moves. This crate repositions the node itself instead: `on_pointer_motion`,
/// `on_pointer_motion_absolute` (below), and
/// [`Runtime::inject_touch_motion`] each call
/// [`Runtime::reposition_drag_icon`] with their own freshly-updated cursor or
/// touch-point layout position, on every motion, for as long as
/// `drag_icon_tree` holds a tree — matching tinywl's own
/// `wlr_scene_node_set_position(&drag_icon->node, cursor->x, cursor->y)`. The
/// icon's own hotspot offset is still applied separately, by wlroots'
/// internal `surface_tree` commit handler on the node this tree parents;
/// this crate only ever positions the outer tree.
///
/// Also links a destroy listener on the drag *icon's* own `events.destroy`
/// (not the drag's — see below), keyed in `Session::drags` by the icon
/// pointer — mirrors `on_new_input`'s `InputDevice::_destroy` pattern (same
/// keying discipline: the pointer handed to the destroy signal is exactly
/// the key this inserts under), used here instead of
/// `Registration::link_toplevel`'s id-carrying variants because a drag icon
/// has no [`ToplevelId`]/[`OutputId`]/[`LayerSurfaceId`] to carry. That
/// listener — not this function — is what clears `drag_icon_tree` back to
/// `None`; see [`on_drag_destroy`]'s own doc for why that must happen before
/// wlroots frees the tree, and for why the icon's destroy (not the drag's)
/// is the correct lifetime boundary to watch: wlroots frees the scene tree
/// on two independent paths — the drag ending normally, and a client
/// destroying the drag-icon surface mid-drag while the drag itself survives
/// with `drag->icon` nulled out — and only `(*icon).events.destroy` fires on
/// both, always in the same synchronous emission that frees the tree.
/// `(*drag).events.destroy` does not fire on the second path at all, which
/// would leave `drag_icon_tree` holding a dangling pointer if that were the
/// signal watched here.
unsafe extern "C" fn on_start_drag<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_seat.events.start_drag`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_drag`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let drag = data.cast::<sys::wlr_drag>();
        if (*drag).icon.is_null() {
            return;
        }
        let Some(overlay) = runtime.band_ptr(Band::Overlay) else {
            return;
        };
        let tree = sys::wlr_scene_drag_icon_create(overlay.as_ptr(), (*drag).icon);
        let Some(tree) = NonNull::new(tree) else {
            return;
        };
        *runtime.inner.drag_icon_tree.borrow_mut() = Some(tree);

        // Linked on the icon's own `events.destroy`, not the drag's — see
        // this function's own doc for why that is the signal that fires on
        // both teardown paths. No `alive` backstop: as for the decoration
        // listeners this mirrors, the icon cannot be freed by anything other
        // than the destroy this very listener watches, so there is no
        // "owner died first" case to guard against. `(*drag).icon` is
        // non-null here — checked above — so dereferencing it to reach its
        // `events` is sound.
        let icon = (*drag).icon;
        let destroy = Registration::link_bare(
            &raw mut (*icon).events.destroy,
            on_drag_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        (*session).drags.borrow_mut().insert(icon as usize, destroy);
    }
}

/// The drag icon is about to be freed. Clear [`RuntimeInner::drag_icon_tree`]
/// *now*, whatever the handler does — the tree `on_start_drag` stored there
/// is a child of this very icon, and wlroots' `drag_icon_destroy` (called
/// either from `seat_handle_drag_destroy` when the drag ends normally, or
/// independently when a client destroys the drag-icon surface mid-drag)
/// frees the scene tree as part of the same teardown that emits this signal,
/// so a read through [`Runtime::drag_icon_position`] after this point without
/// this clear would dereference freed memory.
///
/// Also removes this icon's entry from `Session::drags`, which unlinks this
/// very listener — sound for the same reason `on_input_destroy` and
/// `on_toplevel_decoration_destroy` unlinking themselves is:
/// `wl_signal_emit_mutable` has already advanced its cursor past the firing
/// listener before this callback runs.
unsafe extern "C" fn on_drag_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_start_drag` into this drag icon's own
    // `events.destroy`; the icon is still live memory for the duration of
    // this emission. `data` is the same `*mut wlr_drag_icon` `on_start_drag`
    // linked against — wlroots' `drag_icon_destroy` emits `events.destroy`
    // with the icon itself as the signal data, on both the normal-drag-end
    // path and the icon-surface-destroyed-mid-drag path — so, cast to
    // `usize`, it recovers the exact key that call inserted this entry
    // under regardless of which path fired.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        runtime.inner.drag_icon_tree.borrow_mut().take();
        let key = data as usize;
        let removed = (*session).drags.borrow_mut().remove(&key);
        drop(removed);
    }
}

// -------------------------------------------------------------------------
// Scene-buffer observation (0.20.19)
//
// A `wlr_scene_buffer` announces where it is being displayed through five
// signals, and a compositor that wants any of them has to link listeners into
// that one node. Listeners belong to a run — they call handlers on `S` — but
// the nodes they watch belong to the runtime, so the two are joined by an
// erased hook the run installs on the runtime for its own duration
// (`RuntimeInner::scene_observer`), which is what
// `Runtime::observe_scene_buffer` reaches this file through.
// -------------------------------------------------------------------------

/// `Runtime::observe_scene_buffer`'s implementation, instantiated at this run's
/// `S`.
///
/// Idempotent: observing a node twice leaves one set of listeners, which is
/// what stops a consumer calling this from a `frame` handler every turn from
/// linking a new set each time.
///
/// # Safety
///
/// * `session` must be the `*const Session<'_, S>` this run installed.
/// * `buffer` must point at a live `wlr_scene_buffer` whose embedded node
///   carries `node` as its id.
unsafe fn watch_scene_buffer<S: Handlers>(
    session: *const (),
    node: NodeId,
    buffer: *mut sys::wlr_scene_buffer,
) {
    // SAFETY: forwarded from this function's own contract. Each `link_node`
    // call takes the address of one of the buffer's own signals, every one of
    // which is initialised for the node's whole life, and pairs
    // `(*session)`'s erased pointer with a callback instantiated at the same
    // `S` — the pairing discipline `Bound::session` documents.
    unsafe {
        let session_ptr = session.cast::<Session<'_, S>>();
        if (*session_ptr).scene_buffers.borrow().contains_key(&node) {
            return;
        }

        let events = &raw mut (*buffer).events;
        let outputs_update = Registration::link_node(
            &raw mut (*events).outputs_update,
            on_scene_buffer_outputs_update::<S>,
            session,
            node,
        );
        let output_enter = Registration::link_node(
            &raw mut (*events).output_enter,
            on_scene_buffer_output_enter::<S>,
            session,
            node,
        );
        let output_leave = Registration::link_node(
            &raw mut (*events).output_leave,
            on_scene_buffer_output_leave::<S>,
            session,
            node,
        );
        let output_sample = Registration::link_node(
            &raw mut (*events).output_sample,
            on_scene_buffer_output_sample::<S>,
            session,
            node,
        );
        let frame_done = Registration::link_node(
            &raw mut (*events).frame_done,
            on_scene_buffer_frame_done::<S>,
            session,
            node,
        );
        // The sixth, and the one that makes the other five sound: it removes
        // this row from inside the node's own destroy emission, unlinking every
        // registration here while the signals still exist.
        let destroy = Registration::link_node(
            &raw mut (*buffer).node.events.destroy,
            on_scene_buffer_node_destroy::<S>,
            session,
            node,
        );

        let displaced = (*session_ptr).scene_buffers.borrow_mut().insert(
            node,
            SceneBufferListeners {
                _outputs_update: outputs_update,
                _output_enter: output_enter,
                _output_leave: output_leave,
                _output_sample: output_sample,
                _frame_done: frame_done,
                _destroy: destroy,
            },
        );
        // Bound and dropped after the borrow statement, never inside it: the
        // displaced entry's `Registration::drop`s must not run under a live
        // `RefMut`. Nothing can be displaced here (the lookup above returned
        // early if a row existed), but the discipline is absolute.
        drop(displaced);
    }
}

/// `Runtime::unobserve_scene_buffer`'s implementation.
///
/// # Safety
///
/// `session` must be the `*const Session<'_, S>` this run installed.
unsafe fn unwatch_scene_buffer<S: Handlers>(session: *const (), node: NodeId) {
    // SAFETY: forwarded.
    unsafe {
        let session = session.cast::<Session<'_, S>>();
        let removed = (*session).scene_buffers.borrow_mut().remove(&node);
        // As in `watch_scene_buffer`: the unlinking happens on this line, not
        // under the borrow above.
        drop(removed);
    }
}

/// `Runtime::scene_buffer_observed`'s implementation.
///
/// # Safety
///
/// `session` must be the `*const Session<'_, S>` this run installed.
unsafe fn scene_buffer_is_watched<S: Handlers>(session: *const (), node: NodeId) -> bool {
    // SAFETY: forwarded.
    unsafe {
        let session = session.cast::<Session<'_, S>>();
        (*session).scene_buffers.borrow().contains_key(&node)
    }
}

/// Install this run's runtime-owned handler hooks: the scene-buffer observer
/// and the foreign-toplevel request observer.
///
/// The `S`-carrying half of [`SceneObserverGuard`], which is what clears them
/// again: `run_inner` is generic over `OutputHandler` and cannot name these
/// `Handlers`-bound functions, so `run_all` supplies them through
/// [`RunHooks`]. Both hooks exist because the objects they serve — scene
/// buffers and owned foreign-toplevel handles — outlive any one run while
/// delivery needs that run's session.
fn install_scene_observer<S: Handlers>(runtime: &Runtime, session: *const ()) {
    runtime.set_scene_observer(SceneObserver {
        session,
        watch: watch_scene_buffer::<S>,
        unwatch: unwatch_scene_buffer::<S>,
        is_watching: scene_buffer_is_watched::<S>,
    });
    runtime.set_foreign_toplevel_observer(crate::foreign_toplevel::ForeignToplevelObserver {
        session,
        request: deliver_foreign_toplevel_request::<S>,
    });
}

/// `run`'s counterpart: [`Backend::run`] takes only an `OutputHandler`, which
/// has neither scene-buffer methods to deliver to nor a `ToplevelHandler`, so it
/// installs nothing and both `Runtime::observe_scene_buffer` and a foreign
/// toplevel request report that there is no run to deliver through.
fn no_scene_observer<S>(_runtime: &Runtime, _session: *const ()) {}

/// Clears the runtime's run-scoped observer hooks when the `run_inner` call
/// holding this guard returns, on every exit path — including a panic.
///
/// The hooks it clears hold a raw pointer to that call's own `Session`, so
/// leaving them installed past the return would be a dangling pointer a later
/// observer would follow. Mirrors [`ToplevelTableGuard`] in shape and in why it
/// is a `Drop` guard rather than a statement at the end of the function.
struct SceneObserverGuard<'r>(&'r Runtime);

impl Drop for SceneObserverGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_scene_observer();
    }
}

/// Unlinks this run's listener from the renderer when the `run_inner` call
/// holding this guard returns, on every exit path. It names the `Session`, as
/// the hooks of [`SceneObserverGuard`] do.
struct RendererWatchGuard<'r>(&'r Runtime);

impl Drop for RendererWatchGuard<'_> {
    fn drop(&mut self) {
        self.0.inner.lost_delivery.set(None);
        self.0.watch_renderer();
    }
}

/// The `wlr_scene_output` a scene-buffer signal names, as an id this crate can
/// deliver.
///
/// `None` when the runtime does not know that scene output, which drops the
/// event: an id it never minted is one no handler could act on anyway.
///
/// # Safety
///
/// `raw` must be null or point at a live `wlr_scene_output`.
unsafe fn scene_output_id_of<S>(
    session: *const Session<'_, S>,
    raw: *mut sys::wlr_scene_output,
) -> Option<crate::SceneOutputId> {
    let raw = NonNull::new(raw)?;
    // SAFETY: the caller guarantees `raw` is live; this only compares it
    // against the runtime's recorded pointers.
    unsafe { (*session).runtime.scene_output_id_of(raw) }
}

unsafe extern "C" fn on_scene_buffer_output_enter<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener `watch_scene_buffer`
    // linked into this buffer's `events.output_enter`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. That signal
    // carries a `*mut wlr_scene_output`, live for the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Node(node) = (*bound).kind else {
            return;
        };
        let Some(output) = scene_output_id_of(session, data.cast::<sys::wlr_scene_output>()) else {
            return;
        };
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::SceneBufferOutputEnter(node, output),
            deliver,
        );
    }
}

unsafe extern "C" fn on_scene_buffer_output_leave<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_scene_buffer_output_enter`, for `events.output_leave`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Node(node) = (*bound).kind else {
            return;
        };
        let Some(output) = scene_output_id_of(session, data.cast::<sys::wlr_scene_output>()) else {
            return;
        };
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::SceneBufferOutputLeave(node, output),
            deliver,
        );
    }
}

unsafe extern "C" fn on_scene_buffer_output_sample<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_scene_buffer_output_enter`, except that
    // `events.output_sample` carries a `*mut wlr_scene_output_sample_event`,
    // live for the emission, whose `output` field is the scene output.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Node(node) = (*bound).kind else {
            return;
        };
        let event = data.cast::<sys::wlr_scene_output_sample_event>();
        if event.is_null() {
            return;
        }
        let Some(output) = scene_output_id_of(session, (*event).output) else {
            return;
        };
        let direct_scanout = (*event).direct_scanout;
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::SceneBufferOutputSample(node, output, direct_scanout),
            deliver,
        );
    }
}

unsafe extern "C" fn on_scene_buffer_frame_done<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_scene_buffer_output_sample`, for
    // `events.frame_done`'s `wlr_scene_frame_done_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Node(node) = (*bound).kind else {
            return;
        };
        let event = data.cast::<sys::wlr_scene_frame_done_event>();
        if event.is_null() {
            return;
        }
        let Some(output) = scene_output_id_of(session, (*event).output) else {
            return;
        };
        // Read here, at emission time, rather than at delivery: a deferred
        // frame-done must report the moment wlroots named, not the moment the
        // handler happened to run. Shared with the output commit-family
        // events: `duration_of` saturates the unrepresentable inputs (and a
        // negative `tv_sec` cannot come from a presentation clock), which is
        // what keeps this conversion total inside a C frame.
        let when = crate::scene::duration_of(&(*event).when);
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::SceneBufferFrameDone(node, output, when),
            deliver,
        );
    }
}

unsafe extern "C" fn on_scene_buffer_outputs_update<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_scene_buffer_output_sample`, for
    // `events.outputs_update`'s `wlr_scene_outputs_update_event` — whose
    // `active` array is valid only for this emission, which is exactly why the
    // snapshot below is taken here rather than at delivery.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Node(node) = (*bound).kind else {
            return;
        };
        let event = data.cast::<sys::wlr_scene_outputs_update_event>();
        if event.is_null() {
            return;
        }

        // An entry this crate cannot resolve makes the whole snapshot unusable,
        // not shorter.
        //
        // Recording the survivors wrote a *truncated* list as the authoritative
        // answer, and `scene_buffer_active_outputs` returns it as `Some` —
        // indistinguishable from a correct one, so a compositor deciding which
        // outputs to throttle to, or when to send frame callbacks, silently
        // acts on a monitor list missing a monitor.
        //
        // It is reachable exactly at hotplug, which is when it matters most:
        // `wlr_scene_output_create` runs `scene_output_update_geometry` (and so
        // `update_node_update_outputs`) *before* this crate's
        // `record_scene_output` has given the new output an id, so the new
        // output is in this array with no id yet.
        //
        // Dropping the snapshot makes the query answer `None` — "not known
        // right now" — which is a state the API already has and a caller can
        // act on. The next emission, after the id exists, refreshes it.
        let mut active = Vec::new();
        let mut complete = true;
        if !(*event).active.is_null() {
            for i in 0..(*event).size {
                let raw = *(*event).active.add(i);
                match scene_output_id_of(session, raw) {
                    Some(id) => active.push(id),
                    None => complete = false,
                }
            }
        }
        if complete {
            (*session).runtime.record_scene_buffer_outputs(node, active);
        } else {
            (*session).runtime.forget_scene_buffer_outputs(node);
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SceneBufferOutputsUpdate(node), deliver);
    }
}

/// An observed scene buffer's node is being destroyed.
///
/// Removes the row — and so unlinks all six listeners — from inside the node's
/// own destroy emission, while the signals they are linked into still exist.
/// Self-unlinking mid-emission is sound: `wl_signal_emit_mutable` advances its
/// cursor past the firing listener before calling it.
unsafe extern "C" fn on_scene_buffer_node_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `watch_scene_buffer` into this node's own
    // `events.destroy`; the node is still live memory for this emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Node(node) = (*bound).kind else {
            return;
        };
        // Copied out before the removal below, which frees the `Bound` this
        // callback is running through.
        let runtime = (*session).runtime;
        let removed = (*session).scene_buffers.borrow_mut().remove(&node);
        drop(removed);
        runtime.forget_scene_buffer_outputs(node);
    }
}

/// A client wants one of its surfaces to keep the session from being idle. The
/// runtime knows of it for as long as it is there, in a run or not.
unsafe extern "C" fn on_new_idle_inhibitor<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `register_toplevel_and_input`, whose `session` is paired
    // with this instantiation. The signal carries a live inhibitor, whose surface
    // outlives it. The runtime outlives its own table, which holds the
    // registration.
    unsafe {
        let session = (*bound_of(l)).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let inhibitor = data.cast::<sys::wlr_idle_inhibitor_v1>();
        let Some(surface) = NonNull::new((*inhibitor).surface) else {
            return;
        };
        let link = |signal, notify, kind| {
            let inner = Rc::as_ptr(&runtime.inner).cast::<()>();
            Registration::link(
                signal,
                notify,
                inner,
                std::ptr::null(),
                std::ptr::null(),
                kind,
            )
        };
        let destroy = link(
            &raw mut (*inhibitor).events.destroy,
            on_idle_inhibitor_destroy,
            BoundKind::Bare,
        );
        runtime.record_idle_inhibitor(surface, destroy, || {
            let events = &raw mut (*surface.as_ptr()).events;
            let kind = BoundKind::IdleSurface(surface);
            let has_role = !(*surface.as_ptr()).role.is_null();
            crate::runtime::IdleSurfaceWatch {
                _shown: [
                    link(&raw mut (*events).map, on_idle_surface_shown_or_not, kind),
                    link(&raw mut (*events).unmap, on_idle_surface_shown_or_not, kind),
                ],
                // `install_surface_listeners` is not told of every role, such as one on
                // a surface that nobody knows.
                role: (!has_role).then(|| {
                    link(
                        &raw mut (*events).client_commit,
                        on_idle_surface_client_commit,
                        kind,
                    )
                }),
            }
        });
    }
}

/// A surface with idle inhibitors is mapped or unmapped, which wlroots has noted by
/// now.
unsafe extern "C" fn on_idle_surface_shown_or_not(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_idle_inhibitor_destroy`, but it stays linked.
    let (runtime, kind) = unsafe {
        let bound = bound_of(l);
        (Runtime::from_inner((*bound).session.cast()), (*bound).kind)
    };
    if let BoundKind::IdleSurface(surface) = kind {
        runtime.refresh_idle_inhibited_by(surface);
    }
}

/// A surface with idle inhibitors may have a role that it had not. That unlinks this.
unsafe extern "C" fn on_idle_surface_client_commit(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_idle_inhibitor_destroy`. All that is needed of it is copied
    // before it goes.
    let (runtime, kind) = unsafe {
        let bound = bound_of(l);
        (Runtime::from_inner((*bound).session.cast()), (*bound).kind)
    };
    if let BoundKind::IdleSurface(surface) = kind {
        runtime.refresh_idle_inhibited_by_role(surface);
    }
}

/// An idle inhibitor goes. The signal carries its surface, so it is known by the
/// listener.
unsafe extern "C" fn on_idle_inhibitor_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_idle_inhibitor`, whose `session` is the runtime that
    // holds the registration, and so is live. It is unlinked here, which wlroots
    // has moved on from.
    unsafe {
        let runtime = Runtime::from_inner((*bound_of(l)).session.cast());
        runtime.forget_idle_inhibitor(l as usize);
    }
}

/// A client asked to inhibit shortcuts for one of its surfaces. Track the
/// inhibitor and announce it with its birth state — then activate it right
/// away when it names the surface that already has keyboard focus.
///
/// wlroots births every inhibitor inactive (`active` starts `false`; only a
/// compositor `activate` call flips it), so an unconditional "active" here
/// would block bindings for a background surface that merely *might* take
/// focus later. The focus gate below reads the seat's live
/// `keyboard_state.focused_surface` — the same field read the text-input
/// enter path consults — and activates only on a seat-and-surface match, so
/// the announced state is the enforced one: the client sees `active` iff the
/// compositor's gate will treat it as active. Focus arriving later is the
/// compositor's `set_shortcuts_inhibitor_active` call (Task 4's gate owns
/// focus); losing focus the same in reverse.
unsafe extern "C" fn on_new_shortcuts_inhibitor<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked into `wlr_keyboard_shortcuts_inhibit_manager_v1.events.new_inhibitor`,
    // whose signal carries a live `*mut wlr_keyboard_shortcuts_inhibitor_v1`
    // (the manager passes the object, not a surface — unlike the per-object
    // destroy signal, which is why only the destroy path needs FIX-3).
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let inhibitor = data.cast::<sys::wlr_keyboard_shortcuts_inhibitor_v1>();
        debug_assert!(!data.is_null(), "new_inhibitor emitted with null data");
        let Some(raw) = NonNull::new(inhibitor) else {
            return;
        };
        let destroy = Registration::link_bare(
            &raw mut (*inhibitor).events.destroy,
            on_shortcuts_inhibitor_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        let key = destroy.listener_addr();
        let id = crate::ShortcutsInhibitorId(key);
        // Birth state, read not assumed: wlroots inits `active` to false.
        // SAFETY: `raw` is the live inhibitor just announced; reading two
        // pointer fields and one bool borrows wlroots-owned memory without
        // retaining it.
        let (mut active, seat, surface) = (
            (*raw.as_ptr()).active,
            (*raw.as_ptr()).seat,
            (*raw.as_ptr()).surface,
        );
        if !active
            && !surface.is_null()
            && let Some(focused) = focused_keyboard_surface(runtime)
            && focused.0 == seat
            && focused.1 == surface
        {
            // SAFETY: `raw` is live per above; `activate` only sends the
            // client its `active` event and flips the flag — no borrow is
            // held (the runtime map is untouched so far).
            sys::wlr_keyboard_shortcuts_inhibitor_v1_activate(raw.as_ptr());
            active = true;
        }
        runtime.record_shortcuts_inhibitor(id, raw, active);
        (*session)
            .shortcuts_inhibitors
            .borrow_mut()
            .insert(key, destroy);
        // Copy out, drop every borrow, then emit: a handler that reaches
        // back into the inhibitor table on the event must not deadlock on a
        // still-held borrow — and no borrow crosses the FFI `activate` above
        // or the emit below.
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            crate::dispatch::Event::ShortcutsInhibitorToggled(id, active),
            deliver,
        );
    }
}

/// The seat (if any) and the surface holding its keyboard focus, each as a
/// raw pointer for address comparison only — never dereferenced here.
fn focused_keyboard_surface(
    runtime: &Runtime,
) -> Option<(*mut sys::wlr_seat, *mut sys::wlr_surface)> {
    let seat = runtime.seat_ptr()?;
    // SAFETY: `seat_ptr` returned a live seat; reading
    // `keyboard_state.focused_surface` borrows wlroots-owned memory without
    // retaining it.
    let focused = unsafe { (*seat.as_ptr()).keyboard_state.focused_surface };
    Some((seat.as_ptr(), focused))
}

unsafe extern "C" fn on_shortcuts_inhibitor_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_shortcuts_inhibitor` into the inhibitor's
    // `events.destroy`; inhibitor still live for this emission.
    // wlroots emits with surface as data, so identity from `l`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let key = l as usize;
        let id = crate::ShortcutsInhibitorId(key);
        runtime.forget_shortcuts_inhibitor(id);
        let removed = (*session).shortcuts_inhibitors.borrow_mut().remove(&key);
        drop(removed);
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            crate::dispatch::Event::ShortcutsInhibitorToggled(id, false),
            deliver,
        );
    }
}

/// Track a hardware tablet tool for this run: record it in the runtime
/// table (creating its v2 object when manager and seat exist) and link its
/// destroy listener, so the tool-signal handlers can name it in a
/// `TabletToolUpdate` and its own destroy emission evicts it again.
/// Linking is idempotent — the second call for an already-tracked tool
/// returns the same id without touching the signal.
///
/// # Safety
///
/// `session` must be live for the call; `tool` and `tablet` must be live
/// hardware objects announced by the tablet `device` whose entry owns the
/// listeners calling this (or fabricated equivalents in tests that uphold
/// the same lifetimes).
unsafe fn track_tablet_tool<S: Handlers>(
    session: &Session<'_, S>,
    tool: NonNull<sys::wlr_tablet_tool>,
    tablet: NonNull<sys::wlr_tablet>,
) -> crate::TabletToolId {
    // SAFETY: the caller's guarantees — live session, live tool/tablet —
    // are what `ensure_tablet_tool`'s scan, the signal link below, and the
    // table insert all require.
    unsafe {
        let id = session.runtime.ensure_tablet_tool(tool, tablet);
        let key = tool.as_ptr() as usize;
        if !session.tablet_tools.borrow().contains_key(&key) {
            // Linked on the hardware tool's own `events.destroy`, with no
            // `alive` backstop: as for the idle inhibitor this mirrors, the
            // tool cannot be freed by anything other than the destroy this
            // very listener watches or the device teardown whose sweep in
            // `on_input_destroy` drops this registration first — so there is
            // no "owner died first" case to guard against.
            let destroy = Registration::link_tablet_tool(
                &raw mut (*tool.as_ptr()).events.destroy,
                on_tablet_tool_destroy::<S>,
                (session as *const Session<'_, S>).cast::<()>(),
                tool,
            );
            session.tablet_tools.borrow_mut().insert(key, destroy);
        }
        id
    }
}

/// A hardware tablet tool is going away while its device lives on —
/// upstream drops non-unique tools on proximity-out. Evict exactly this
/// tool's address so a later tool allocated at the same address is tracked
/// fresh: a stale entry would make `ensure_tablet_tool` early-return and
/// skip the new tool's v2 creation.
unsafe extern "C" fn on_tablet_tool_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `track_tablet_tool` into one hardware tool's
    // `events.destroy`; the tool is still live for this emission. `data`
    // is intentionally unread (FIX-3): identity comes from the bound slot.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        debug_assert!(
            matches!((*bound).kind, BoundKind::TabletTool(_)),
            "tablet-tool destroy fired without a bound tool"
        );
        let BoundKind::TabletTool(tool) = (*bound).kind else {
            return;
        };
        let key = tool.as_ptr() as usize;
        runtime.forget_tablet_tool(tool);
        // Removed, not merely looked up: dropping the entry unlinks this
        // very listener — sound because `wl_signal_emit_mutable` has
        // already advanced its cursor past the firing listener, the same
        // idiom `on_idle_inhibitor_destroy` relies on.
        let removed = (*session).tablet_tools.borrow_mut().remove(&key);
        drop(removed);
    }
}

/// Announce one tablet-tool signal as an id-only `TabletToolUpdate`.
///
/// Notification only, deliberately: wlroots forwards nothing itself — a
/// `wlr_tablet.events.*` emission reaches no client until the compositor
/// drives the tool's `wlr_tablet_v2_tablet_tool` with the matching
/// `wlr_send_tablet_v2_*` call (future safe wrappers), so there is no
/// forward here to gate and no client state to settle first. What the
/// handler *does* settle is tracking: `ensure_tablet_tool` records the
/// hardware tool (creating its v2 object when manager and seat exist) and
/// its borrow ends before the emit below, so a handler reaching back into
/// the tablet table never deadlocks — and no borrow crosses the emit.
fn emit_tablet_tool_event<S: Handlers>(
    session: &Session<'_, S>,
    tablet: *mut sys::wlr_tablet,
    tool: *mut sys::wlr_tablet_tool,
    pressed: bool,
) {
    debug_assert!(
        !tablet.is_null() && !tool.is_null(),
        "tablet tool event with null tablet/tool"
    );
    let (Some(tablet), Some(tool)) = (NonNull::new(tablet), NonNull::new(tool)) else {
        return;
    };
    // SAFETY: `session` is live per the caller's signal emission, and the
    // tool/tablet are the live objects that emission delivered.
    let id = unsafe { track_tablet_tool(session, tool, tablet) };
    let deliver = session.deliver;
    // SAFETY: `emit`'s contract — `session` outlives the call and no `&mut S`
    // is live (any reentrant emit defers). The same call every other
    // `on_*` handler in this file makes.
    unsafe {
        session
            .dispatcher
            .emit(session, Event::TabletToolUpdate(id), deliver);
    }
    // Last, as for a button.
    let at = session.runtime.inner.tablet_tool_at.get();
    if let (true, Some((x, y))) = (pressed, at) {
        let surface = session.runtime.leaf_surface_at(x, y).map(|hit| hit.0);
        // SAFETY: a surface that was just found in the scene is live.
        unsafe {
            session
                .runtime
                .record_input_client(surface.unwrap_or(std::ptr::null_mut()));
        }
    }
}

/// Note where a tool of `tablet` is, at `x` and `y` from 0 to 1 on it.
///
/// # Safety
///
/// `tablet` must be null or live.
unsafe fn note_tablet_tool_at(runtime: &Runtime, tablet: *mut sys::wlr_tablet, x: f64, y: f64) {
    let Some(cursor) = runtime.placed_cursor_ptr().filter(|_| !tablet.is_null()) else {
        return;
    };
    // SAFETY: the cursor is this runtime's own, and the tablet is live. wlroots
    // takes NaN for the cursor's own coordinate, so that one is put right.
    let (lx, ly) = unsafe {
        let device = &raw mut (*tablet).base;
        let (mut lx, mut ly) = (0.0, 0.0);
        sys::wlr_cursor_absolute_to_layout_coords(cursor.as_ptr(), device, x, y, &mut lx, &mut ly);
        (lx, ly)
    };
    let before = runtime.inner.tablet_tool_at.get().unwrap_or((lx, ly));
    runtime.inner.tablet_tool_at.set(Some((
        if x.is_nan() { before.0 } else { lx },
        if y.is_nan() { before.1 } else { ly },
    )));
}

/// A tablet tool entered or left proximity. Carries the tool (and tablet)
/// in its event, so identity needs no side channel.
unsafe extern "C" fn on_tablet_tool_proximity<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live tablet's
    // `events.proximity`, whose data is a live
    // `wlr_tablet_tool_proximity_event` for the duration of the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_tablet_tool_proximity_event>();
        debug_assert!(!data.is_null(), "proximity emitted with null data");
        if ev.is_null() {
            return;
        }
        note_tablet_tool_at((*session).runtime, (*ev).tablet, (*ev).x, (*ev).y);
        emit_tablet_tool_event(&*session, (*ev).tablet, (*ev).tool, false);
    }
}

/// A tablet tool moved, changed pressure/tilt, or scrolled its wheel. Same
/// shape as proximity: the event names the tool.
unsafe extern "C" fn on_tablet_tool_axis<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live tablet's `events.axis`,
    // whose data is a live `wlr_tablet_tool_axis_event` for the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_tablet_tool_axis_event>();
        debug_assert!(!data.is_null(), "axis emitted with null data");
        if ev.is_null() {
            return;
        }
        // NaN leaves a coordinate as it was: only one may have changed.
        let axes = (*ev).updated_axes;
        let changed = |axis: sys::wlr_tablet_tool_axes, at| {
            if axes & axis.0 != 0 { at } else { f64::NAN }
        };
        let x = changed(sys::wlr_tablet_tool_axes::WLR_TABLET_TOOL_AXIS_X, (*ev).x);
        let y = changed(sys::wlr_tablet_tool_axes::WLR_TABLET_TOOL_AXIS_Y, (*ev).y);
        note_tablet_tool_at((*session).runtime, (*ev).tablet, x, y);
        emit_tablet_tool_event(&*session, (*ev).tablet, (*ev).tool, false);
    }
}

/// A tablet tool tip touched down or lifted. Same shape as proximity: the
/// event names the tool.
unsafe extern "C" fn on_tablet_tool_tip<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live tablet's `events.tip`,
    // whose data is a live `wlr_tablet_tool_tip_event` for the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_tablet_tool_tip_event>();
        debug_assert!(!data.is_null(), "tip emitted with null data");
        if ev.is_null() {
            return;
        }
        note_tablet_tool_at((*session).runtime, (*ev).tablet, (*ev).x, (*ev).y);
        let pressed = (*ev).state == sys::wlr_tablet_tool_tip_state::WLR_TABLET_TOOL_TIP_DOWN;
        emit_tablet_tool_event(&*session, (*ev).tablet, (*ev).tool, pressed);
    }
}

/// A tablet tool button pressed or released. Same shape as proximity: the
/// event names the tool.
unsafe extern "C" fn on_tablet_tool_button<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live tablet's `events.button`,
    // whose data is a live `wlr_tablet_tool_button_event` for the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_tablet_tool_button_event>();
        debug_assert!(!data.is_null(), "button emitted with null data");
        if ev.is_null() {
            return;
        }
        let pressed = (*ev).state == sys::wlr_button_state::WLR_BUTTON_PRESSED;
        emit_tablet_tool_event(&*session, (*ev).tablet, (*ev).tool, pressed);
    }
}

/// Announce one tablet-pad signal as an id-only `TabletPadUpdate`.
///
/// Notification only, for the same reason `emit_tablet_tool_event` gives:
/// pad feedback flows through the pad's `wlr_tablet_v2_tablet_pad` grabs,
/// driven by the compositor. The pad is recovered from the bound slot —
/// pad events name no pad — and an untracked pad (its device was announced
/// before any tablet manager existed, say) is skipped rather than announced
/// with an id that resolves to nothing.
fn emit_tablet_pad_event<S: Handlers>(session: &Session<'_, S>, pad: NonNull<sys::wlr_tablet_pad>) {
    // SAFETY: the slot was set at link time from the live pad, and the
    // listener is owned by the pad device's own entry — unlinked
    // synchronously on device destroy — so the pad outlives any emission.
    // Only compared, never dereferenced.
    let id = unsafe { session.runtime.try_tablet_pad(pad.as_ptr()) };
    let Some(id) = id else { return };
    let deliver = session.deliver;
    // SAFETY: as for `emit_tablet_tool_event`.
    unsafe {
        session
            .dispatcher
            .emit(session, Event::TabletPadUpdate(id), deliver);
    }
}

/// A tablet pad button pressed or released.
unsafe extern "C" fn on_tablet_pad_button<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` via `link_tablet_pad` into one pad's
    // `events.button`. `data` is intentionally unread: pad events carry no
    // pad pointer, so identity comes from the bound slot (see
    // [`BoundKind::TabletPad`]).
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        debug_assert!(
            matches!((*bound).kind, BoundKind::TabletPad(_)),
            "tablet-pad button fired without a bound pad"
        );
        let BoundKind::TabletPad(pad) = (*bound).kind else {
            return;
        };
        emit_tablet_pad_event(&*session, pad);
    }
}

/// A tablet pad ring rotated.
unsafe extern "C" fn on_tablet_pad_ring<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_tablet_pad_button`, into the same pad's
    // `events.ring`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        debug_assert!(
            matches!((*bound).kind, BoundKind::TabletPad(_)),
            "tablet-pad ring fired without a bound pad"
        );
        let BoundKind::TabletPad(pad) = (*bound).kind else {
            return;
        };
        emit_tablet_pad_event(&*session, pad);
    }
}

/// A tablet pad strip slid.
unsafe extern "C" fn on_tablet_pad_strip<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_tablet_pad_button`, into the same pad's
    // `events.strip`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        debug_assert!(
            matches!((*bound).kind, BoundKind::TabletPad(_)),
            "tablet-pad strip fired without a bound pad"
        );
        let BoundKind::TabletPad(pad) = (*bound).kind else {
            return;
        };
        emit_tablet_pad_event(&*session, pad);
    }
}

/// A client bound `zwp_pointer_constraints_v1` and requested a constraint
/// (confine or lock) on one of its surfaces. Links this run's `set_region` and
/// `destroy` listeners on the constraint's own signals and records them in
/// `Session::pointer_constraints`, keyed by the `destroy` listener's own
/// address — the same keying discipline every other destroy-tracked table here
/// uses, so identity never depends on what the destroy signal happens to pass
/// as `data` (it passes the constraint, but this code does not rely on that).
///
/// This is lifecycle + observability only: it does **not** activate the
/// constraint. Which constraint becomes the active one — and the motion
/// suppression/clamp it then drives — is the enforcement path's job, landing in
/// a follow-up task; a freshly created constraint stays inactive here and that
/// path picks it up on the next focus resolution.
unsafe extern "C" fn on_new_pointer_constraint<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_pointer_constraints_v1.events.new_constraint`, whose `session` is
    // the `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_pointer_constraint_v1`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let Some(constraint) = NonNull::new(data.cast::<sys::wlr_pointer_constraint_v1>()) else {
            return;
        };

        // Linked on the constraint's own `set_region`/`destroy`. No `alive`
        // backstop, as for the idle inhibitor this mirrors: the constraint
        // cannot be freed by anything other than the destroy this very listener
        // watches, so there is no "owner died first" case to guard against.
        let set_region = Registration::link_bare(
            &raw mut (*constraint.as_ptr()).events.set_region,
            on_pointer_constraint_set_region::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        let destroy = Registration::link_bare(
            &raw mut (*constraint.as_ptr()).events.destroy,
            on_pointer_constraint_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        // Key by the destroy listener's own address: the destroy handler
        // recovers the same key from the `l` it is handed, never from the
        // signal `data`.
        let key = destroy.listener_addr();
        (*session).pointer_constraints.borrow_mut().insert(
            key,
            PointerConstraintListeners {
                _set_region: set_region,
                _destroy: destroy,
                constraint,
            },
        );
    }
}

/// A client bound `zwp_text_input_v3`: it declared an editable field the
/// input-method relay can drive. Links this text-input's `enable`/`commit`/
/// `disable`/`destroy` listeners on its own signals and records it in
/// [`RuntimeInner::text_inputs`](crate::runtime::RuntimeInner), keyed by the
/// `destroy` listener's own address — the same destroy-keying discipline
/// `on_new_pointer_constraint` uses, so identity never depends on the signal
/// `data`. The IME tables live on `RuntimeInner`, reached through the session's
/// `runtime` reference.
///
/// This is lifecycle + tracking only: the `enable`/`commit`/`disable` listeners
/// are inert stubs here and gain their relay behaviour in later tasks (A4–A7).
/// The owning client is captured so the relay can later match a text-input to
/// an input-method on the same client.
unsafe extern "C" fn on_new_text_input<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    use sys::wayland_sys::ffi_dispatch;
    #[allow(unused_imports)]
    use sys::wayland_sys::server::*;

    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_text_input_manager_v3.events.new_text_input`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal carries
    // a live `*mut wlr_text_input_v3`, and its `resource` is a live
    // `wl_resource` for this call — `wl_resource_get_client` only reads it.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let Some(ti) = NonNull::new(data.cast::<sys::wlr_text_input_v3>()) else {
            return;
        };
        // libwayland's `wl_resource_get_client` is not in the wlroots bindings,
        // so reach it through `ffi_dispatch!` exactly as `Toplevel::client_pid`
        // does; the returned `*mut wl_client` is `wayland-sys`' own type, which
        // is what `TextInputEntry::client` is typed as.
        let client = ffi_dispatch!(
            sys::wayland_sys::server::wayland_server_handle(),
            wl_resource_get_client,
            (*ti.as_ptr()).resource
        );
        // Linked on the text-input's own signals. No `alive` backstop, matching
        // `on_new_pointer_constraint`: the object cannot be freed by anything
        // other than the `destroy` this very entry watches, which unlinks all
        // four listeners together when the entry is dropped.
        //
        // `enable`/`commit`/`disable` are linked with `link_text_input` so each
        // carries `ti` in its `BoundKind::TextInput`: wlroots 0.20 emits those
        // three lifecycle signals with a **null** `data`, so the handlers
        // recover the object from `Bound`, not the signal (the same discipline
        // `on_toplevel_map` follows for `wlr_surface.events.map`). `destroy`
        // needs no object identity — it recovers its entry by the firing
        // listener's own address — so it stays on `link_bare`.
        let enable = Registration::link_text_input(
            &raw mut (*ti.as_ptr()).events.enable,
            on_text_input_enable::<S>,
            (*bound).session,
            ti,
        );
        let commit = Registration::link_text_input(
            &raw mut (*ti.as_ptr()).events.commit,
            on_text_input_commit::<S>,
            (*bound).session,
            ti,
        );
        let disable = Registration::link_text_input(
            &raw mut (*ti.as_ptr()).events.disable,
            on_text_input_disable::<S>,
            (*bound).session,
            ti,
        );
        let destroy = Registration::link_bare(
            &raw mut (*ti.as_ptr()).events.destroy,
            on_text_input_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        // Key by the destroy listener's own address: `on_text_input_destroy`
        // recovers the same key from the `l` it is handed, never from `data`.
        let key = destroy.listener_addr();
        runtime.inner.text_inputs.borrow_mut().insert(
            key,
            crate::runtime::TextInputEntry {
                raw: ti,
                client,
                _listeners: [enable, commit, disable, destroy],
            },
        );

        // Enter-on-create-if-focused: `relay_keyboard_focus` fires only on a
        // focus *change*, so a text-input created while its client's surface
        // already holds keyboard focus would never receive `enter` and could
        // never `enable`→activate the IME. sway sends `enter` in exactly this
        // case. If the seat's current keyboard focus is a surface owned by this
        // text-input's own client, send `enter` now so its `focused_surface`
        // (the wlroots source of truth) is set and a later `enable` can drive
        // activation.
        if let Some(seat) = runtime.seat_ptr() {
            // SAFETY: `seat` is a live `wlr_seat` for the runtime's lifetime;
            // reading `keyboard_state.focused_surface` is a field read.
            let focused_surface = (*seat.as_ptr()).keyboard_state.focused_surface;
            if !focused_surface.is_null()
                && crate::runtime::Runtime::surface_client(focused_surface) == client
            {
                // SAFETY: `ti` is the just-registered live text-input, so its
                // key resolves; the focused surface is non-null and live
                // (checked above), satisfying `send_enter`'s contract.
                if let Some(key) = runtime.text_input_key_for(ti.as_ptr())
                    && let Some(entered) = crate::runtime::EnteredTextInput::of(runtime, key)
                {
                    entered.send_enter(focused_surface);
                }
            }
        }
    }
}

/// A client bound `zwp_input_method_v2`. Decision #3: at most one input-method
/// per seat is tracked. If one is already bound, the newcomer is sent
/// `unavailable` and **not** tracked — it links no listeners and the client
/// tears it down, so there is nothing to unlink later. Otherwise it becomes the
/// single [`RuntimeInner::input_method`](crate::runtime::RuntimeInner) entry
/// with its `commit`/`destroy`/`new_popup_surface`/`grab_keyboard` listeners
/// linked.
unsafe extern "C" fn on_new_input_method<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_input_method_manager_v2.events.new_input_method`, whose `session` is
    // the `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_input_method_v2`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let Some(im) = NonNull::new(data.cast::<sys::wlr_input_method_v2>()) else {
            return;
        };
        if runtime.inner.input_method.borrow().is_some() {
            // A second input-method: refuse it. `send_unavailable` is the
            // protocol's own "some other client already has the seat" reply.
            // SAFETY: `im` is the live just-bound input-method checked above.
            crate::runtime::ImeActivation::refuse(im.as_ptr());
            return;
        }
        // `commit` is linked with `link_input_method` so it carries `im` in its
        // `BoundKind::InputMethod`: wlroots 0.20 emits `events.commit` with a
        // **null** `data`, so `on_input_method_commit` recovers the object from
        // `Bound`, not the signal (the `on_toplevel_map` discipline). `destroy`
        // recovers the tracked entry by listener address and needs no identity,
        // so it stays on `link_bare`.
        let commit = Registration::link_input_method(
            &raw mut (*im.as_ptr()).events.commit,
            on_input_method_commit::<S>,
            (*bound).session,
            im,
        );
        let destroy = Registration::link_bare(
            &raw mut (*im.as_ptr()).events.destroy,
            on_input_method_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        // `new_popup_surface` and `grab_keyboard` are creation signals: each
        // carries the newly created object in its `data` (a
        // `wlr_input_popup_surface_v2*` and a `wlr_input_method_keyboard_grab_v2*`
        // respectively, the `wlr_input_method_manager_v2.events.new_input_method`
        // convention this very handler is reached by), so their notify functions
        // recover the object from `data`, not from `Bound`. They need no object
        // identity of their own and stay on `link_bare`. Both are dropped when
        // this entry drops (on the IME's own destroy, from inside that emission),
        // so `alive` is null — the stronger claim — as for `commit`/`destroy`.
        let new_popup_surface = Registration::link_bare(
            &raw mut (*im.as_ptr()).events.new_popup_surface,
            on_input_method_new_popup_surface::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        let grab_keyboard = Registration::link_bare(
            &raw mut (*im.as_ptr()).events.grab_keyboard,
            on_input_method_grab_keyboard::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        *runtime.inner.input_method.borrow_mut() = Some(crate::runtime::InputMethodEntry {
            raw: im,
            focused_text_input: None,
            keyboard_grab: None,
            is_grab_bypassed: false,
            keyboard_grab_destroy: None,
            grab_keys: Vec::new(),
            _listeners: vec![commit, destroy, new_popup_surface, grab_keyboard],
        });
    }
}

/// The text-input is about to be freed. Removes its entry from
/// [`RuntimeInner::text_inputs`](crate::runtime::RuntimeInner) — keyed by the
/// firing listener's own address (`l`), never the signal `data` — which drops
/// and so unlinks its four listeners together, sound for the same reason
/// `on_pointer_constraint_destroy` is: `wl_signal_emit_mutable` has advanced its
/// cursor past this listener before the callback runs. If the removed
/// text-input was the one the input-method's `focused_text_input` named, the
/// IME is first deactivated — `wlr_input_method_v2_send_deactivate` +
/// `send_done`, matching [`on_text_input_disable`] and
/// [`Runtime::relay_keyboard_focus`]'s leave-path — so destroying an
/// enabled+focused text-input without a preceding focus change cannot leave the
/// IME believing it is still activated; then that back-reference is cleared so
/// it never points at a freed key.
unsafe extern "C" fn on_text_input_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_text_input` into this text-input's own
    // `events.destroy`; the text-input is still live memory for this emission.
    // Identity comes from `l` — the address of this handler's own listener,
    // under which the entry was keyed — never from the signal `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let key = l as usize;
        let removed = runtime.inner.text_inputs.borrow_mut().remove(&key);
        // Was the destroyed text-input the one driving the IME? Destroying
        // it without a preceding focus change would otherwise leave the IME
        // believing it is still activated, unbalancing the next `enable`'s
        // `activate`. The borrow ends with this block, before any emit below.
        let was_driving = removed.is_some() && {
            let mut im = runtime.inner.input_method.borrow_mut();
            match im.as_mut() {
                Some(entry) if entry.focused_text_input == Some(key) => {
                    entry.focused_text_input = None;
                    true
                }
                _ => false,
            }
        };
        if was_driving {
            // Deactivate identically to `on_text_input_disable` and
            // `relay_keyboard_focus`'s leave-path: deactivate, done, then
            // clear (cleared above, before the borrow ended — the wire order
            // is unchanged). The entry existed a moment ago and nothing runs
            // between, so the session resolves; a stale miss no-ops.
            if let Some(activation) = crate::runtime::ImeActivation::of(runtime) {
                activation.deactivate();
            }
            // The deactivate above has settled: tell the compositor the IME
            // deactivated, so it can hide whatever overlay the committed
            // state was showing. The event carries no payload, and no borrow
            // is held here (the table borrows ended before the deactivate;
            // the token holds none), so emitting cannot deadlock a handler
            // that reads the tables back.
            let deliver = (*session).deliver;
            (*session)
                .dispatcher
                .emit(&*session, Event::InputMethodDeactivated, deliver);
        }
        drop(removed);
    }
}

/// The input-method is about to be freed. Clears the single
/// [`RuntimeInner::input_method`](crate::runtime::RuntimeInner) slot — which
/// drops and so unlinks its listeners — but only when the firing listener (`l`)
/// belongs to the currently tracked input-method, matched against the destroy
/// listener's stored address. A refused second input-method links no destroy
/// listener and so never reaches here; the guard additionally means a stale
/// fire can never evict a different, later-bound input-method.
unsafe extern "C" fn on_input_method_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input_method` into this IME's own
    // `events.destroy`; the IME is still live memory for this emission.
    // Identity comes from `l`, never the signal `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let key = l as usize;
        let is_current = runtime
            .inner
            .input_method
            .borrow()
            .as_ref()
            .is_some_and(|entry| entry._listeners.iter().any(|r| r.listener_addr() == key));
        if is_current {
            *runtime.inner.input_method.borrow_mut() = None;
            // The teardown above has settled: tell the compositor the IME
            // went away, so it can hide whatever overlay the committed state
            // was showing. Emitted whenever a bound IME is evicted — even one
            // never activated — and never when none was bound (`is_current`
            // false: a stale fire, or a refused second IME that was never
            // tracked). The choice is deliberate over-notification on a rare
            // path: the overlay-hide must fire whenever composition could
            // have been visible, and the destroy site cannot prove it was
            // not. The event carries no id, so no payload goes stale with
            // the eviction; the borrow ended with the assignment above, so
            // emitting cannot deadlock a handler that reads the tables back.
            let deliver = (*session).deliver;
            (*session)
                .dispatcher
                .emit(&*session, Event::InputMethodDeactivated, deliver);
        }
    }
}

/// The bound input-method created a `zwp_input_method_v2` popup surface — a
/// candidate-list surface it wants placed near the text cursor. Tracks it in
/// [`RuntimeInner::input_method_popups`](crate::runtime::RuntimeInner), keyed by
/// its own `destroy` listener's address, and links that `destroy` listener; the
/// scene placement (`Runtime::add_input_popup_in_band`) and the
/// text-input-rectangle send (`Runtime::send_input_popup_rectangle`) consume
/// this table.
///
/// This is a **creation** signal: wlroots emits
/// `wlr_input_method_v2.events.new_popup_surface` with the freshly created
/// `wlr_input_popup_surface_v2*` as its `data` (the same convention the manager
/// `new_input_method` signal `on_new_input_method` reads follows), so the new
/// object is recovered from `data`, not from `Bound`. The popup's own `destroy`
/// is a per-object lifecycle signal, so [`on_input_method_popup_destroy`]
/// recovers its entry by the firing listener's address (`l`) instead — the same
/// destroy-keying discipline `on_new_text_input`/`on_new_pointer_constraint`
/// use, which never depends on the signal `data`.
unsafe extern "C" fn on_input_method_new_popup_surface<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener `on_new_input_method`
    // linked into this IME's `events.new_popup_surface`, whose `session` is the
    // `*const Session<'_, S>` paired with that instantiation. The signal carries
    // a live `*mut wlr_input_popup_surface_v2`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        // A null `data` here would be a wlroots protocol violation — creation
        // signals always carry the fresh object — so fail loudly in debug
        // rather than silently tracking nothing.
        debug_assert!(!data.is_null(), "new_popup_surface emitted with null data");
        let Some(popup) = NonNull::new(data.cast::<sys::wlr_input_popup_surface_v2>()) else {
            return;
        };
        // Linked on the popup's own `destroy`. No `alive` backstop, matching the
        // text-input and pointer-constraint entries: the popup cannot be freed by
        // anything other than the `destroy` this entry watches, which evicts the
        // entry — and so unlinks the listener — from inside that emission.
        let destroy = Registration::link_bare(
            &raw mut (*popup.as_ptr()).events.destroy,
            on_input_method_popup_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        // Key by the destroy listener's own address: `on_input_method_popup_destroy`
        // recovers the same key from the `l` it is handed, never from `data`.
        let key = destroy.listener_addr();
        runtime.inner.input_method_popups.borrow_mut().insert(
            key,
            crate::runtime::InputPopupEntry {
                raw: popup,
                node: None,
                _destroy: destroy,
            },
        );
        // Announce the popup once its entry is recorded, so the id the handler
        // receives resolves through the runtime table (`add_input_popup_in_band`,
        // `input_popup_surface`). Mirrors the `SessionLockChanged` emit shape:
        // read `deliver`, then `dispatcher.emit`. The borrow above is released
        // before this — a handler that reaches back into the popup table on
        // this event must not deadlock on a still-held borrow.
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::InputMethodPopupCreated(crate::InputPopupSurfaceId(key)),
            deliver,
        );
    }
}

/// An input-method popup surface is about to be freed. Removes its entry from
/// [`RuntimeInner::input_method_popups`](crate::runtime::RuntimeInner) — keyed
/// by the firing listener's own address (`l`), never the signal `data` — which
/// drops and so unlinks its `destroy` listener, sound for the same reason
/// `on_text_input_destroy` is: `wl_signal_emit_mutable` has advanced its cursor
/// past this listener before the callback runs.
///
/// If A10 placed the popup in the scene, its scene node is destroyed here too.
/// The `wlr_input_popup_surface_v2` role object is freed now, but the protocol
/// requires the client to keep the underlying `wl_surface` alive as long as the
/// popup object existed — so the surface has *not* been destroyed yet. The
/// scene subsurface tree [`add_input_popup_in_band`](crate::Runtime::add_input_popup_in_band)
/// created auto-destroys on that *surface's* destroy, not the popup's, so
/// without this the tree would linger in the scene graph (orphaned, possibly
/// still visible) with the crate's only handle to it discarded.
/// [`Runtime::destroy_node`](crate::Runtime::destroy_node) runs
/// `wlr_scene_node_destroy`, which unlinks the subsurface tree's own
/// surface-destroy listener — so the later `wl_surface` destroy will not
/// double-free — and clears the node's `alive` bookkeeping, so the now-stale
/// [`NodeId`](crate::NodeId) cannot double-destroy either.
unsafe extern "C" fn on_input_method_popup_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_input_method_new_popup_surface` into this popup's own
    // `events.destroy`; the popup is still live memory for this emission.
    // Identity comes from `l` — the address under which the entry was keyed —
    // never from the signal `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let key = l as usize;
        // Evict first (dropping the entry unlinks this `destroy` listener), then
        // destroy the popup's scene node through the same `Owned`-node path every
        // node this crate creates is torn down by. `destroy_node` never borrows
        // `input_method_popups`, so the borrow is released before the call.
        // Refusal (a live scene walk) is a leak with no remaining handle, so it
        // is asserted rather than silent: the destroy emission must never land
        // inside a scene walk.
        let entry = runtime.inner.input_method_popups.borrow_mut().remove(&key);
        if let Some(node) = entry.and_then(|entry| entry.node) {
            // A live scene walk here would make `destroy_node` refuse and leak
            // the node with no remaining handle — assert the emission never
            // lands inside one. A stale id (scene torn down first) still
            // misses silently.
            debug_assert!(
                !runtime.scene_is_being_walked(),
                "popup destroy emitted inside a live scene walk; its node will leak"
            );
            runtime.destroy_node(node);
        }
        // Notify the compositor after the crate's own teardown (entry evicted,
        // scene node destroyed), so its `popup_surface_destroyed` runs against a
        // consistent runtime — the id is stale for resolution by design and only
        // names which popup went away. Same emit shape as the creation site.
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::InputMethodPopupDestroyed(crate::InputPopupSurfaceId(key)),
            deliver,
        );
    }
}

/// The input-method's held keyboard grab, if any — copied out of the runtime
/// table with the borrow released before return, so callers can hand the
/// pointer to FFI without risking a `RefCell` re-entrancy panic (a client's
/// grab handler can touch `input_method` again through `send_key`).
///
/// The single site for the resolution `on_key`/`on_modifiers` share: the
/// grab's storage must never evolve in one key path and not the other.
fn input_method_grab(runtime: &Runtime) -> Option<NonNull<sys::wlr_input_method_keyboard_grab_v2>> {
    runtime
        .inner
        .input_method
        .borrow()
        .as_ref()
        .and_then(|e| e.keyboard_grab)
}

/// The input-method's keyboard grab if keys go to it now. While the session is
/// locked they do not: they are the lock screen's, and an input method has no
/// business reading a password.
fn key_receiving_grab(
    runtime: &Runtime,
) -> Option<NonNull<sys::wlr_input_method_keyboard_grab_v2>> {
    if runtime.is_session_locked() {
        return None;
    }
    input_method_grab(runtime)
}

/// Whether what is typed goes past the input method's grab: see
/// [`InputMethodEntry`](crate::runtime::InputMethodEntry)`::is_grab_bypassed`.
fn is_grab_bypassed(runtime: &Runtime) -> bool {
    let input_method = runtime.inner.input_method.borrow();
    input_method
        .as_ref()
        .is_some_and(|entry| entry.is_grab_bypassed)
}

/// The input method's keyboard grab, if it is to get this key: a press whenever
/// keys go to it at all, and a release only if it got the press. One pressed
/// before the grab, or while the session was locked, is the seat's to release.
///
/// Not one that it sends on itself, with a virtual keyboard of its own: it would do
/// that again, and so on without end.
fn grab_for_key(
    runtime: &Runtime,
    key: crate::key_queue::Key,
    pressed: bool,
    consumed: bool,
) -> Option<NonNull<sys::wlr_input_method_keyboard_grab_v2>> {
    let grab = key_receiving_grab(runtime)?;
    let source = runtime.keyboard_at(key.0);
    let is_own = source.is_some_and(|it| runtime.is_of_input_method(it));
    let mut input_method = runtime.inner.input_method.borrow_mut();
    let entry = input_method.as_mut()?;
    let keys = &mut entry.grab_keys;
    if pressed {
        if entry.is_grab_bypassed || is_own {
            return None;
        }
        if !consumed {
            keys.push(key);
        }
        return Some(grab);
    }
    let at = keys.iter().position(|down| *down == key)?;
    keys.swap_remove(at);
    Some(grab)
}

/// Let go of every key and modifier for the input method's keyboard grab, which
/// will not see them released: [`key_receiving_grab`] is about to end.
pub(crate) fn release_input_method_keys(runtime: &Runtime) {
    let Some(grab) = key_receiving_grab(runtime) else {
        return;
    };
    // SAFETY: the grab is live, as its destroy listener takes it out first, and its
    // keyboard is live or null.
    unsafe {
        // The keys are of all the keyboards.
        let held = runtime
            .inner
            .input_method
            .borrow_mut()
            .as_mut()
            .map(|entry| std::mem::take(&mut entry.grab_keys))
            .unwrap_or_default();
        for (_, keycode) in held {
            sys::wlr_input_method_keyboard_grab_v2_send_key(
                grab.as_ptr(),
                0,
                keycode,
                sys::wl_keyboard_key_state::WL_KEYBOARD_KEY_STATE_RELEASED.0,
            );
        }
        let kb = (*grab.as_ptr()).keyboard;
        if kb.is_null() {
            return;
        }
        let mut modifiers = sys::wlr_keyboard_modifiers {
            depressed: 0,
            latched: 0,
            locked: (*kb).modifiers.locked,
            group: (*kb).modifiers.group,
        };
        sys::wlr_input_method_keyboard_grab_v2_send_modifiers(grab.as_ptr(), &raw mut modifiers);
    }
}

/// Re-point a held input-method keyboard grab at `kb` after the seat's
/// keyboard changes. The grab reads the seat keyboard exactly once, when it
/// is created — without this, a keyboard attached (or replaced) while a grab
/// is held leaves the grab on the old keyboard, or on none at all (a grab
/// created before any keyboard exists skips `set_keyboard` at creation):
/// keymap-less, while `on_key`/`on_modifiers` keep routing keys to it.
///
/// Not while the session is locked: this tells the grab which modifiers are
/// down. [`on_session_unlock`] catches up.
///
/// # Safety
///
/// `kb` must be live.
pub(crate) unsafe fn resync_input_method_grab_keyboard(
    runtime: &Runtime,
    kb: *mut sys::wlr_keyboard,
) {
    if let Some(grab) = key_receiving_grab(runtime) {
        // SAFETY: the caller guarantees the keyboard. The grab is live, as its
        // destroy listener takes it out first.
        unsafe { set_grab_keyboard(runtime, grab, NonNull::new_unchecked(kb)) };
    }
}

/// Have `grab` read keys by `kb`, with the modifiers that a key on it is typed with.
///
/// # Safety
///
/// Both must be live.
unsafe fn set_grab_keyboard(
    runtime: &Runtime,
    grab: NonNull<sys::wlr_input_method_keyboard_grab_v2>,
    kb: NonNull<sys::wlr_keyboard>,
) {
    // SAFETY: the caller's.
    unsafe {
        sys::wlr_input_method_keyboard_grab_v2_set_keyboard(grab.as_ptr(), kb.as_ptr());
        // It has told of those on this one alone.
        let modifiers = runtime.modifiers_of(kb);
        if modifiers != ModifierState::of(kb) {
            let mut modifiers = modifiers.to_raw();
            let modifiers = &raw mut modifiers;
            sys::wlr_input_method_keyboard_grab_v2_send_modifiers(grab.as_ptr(), modifiers);
        }
    }
}

impl Runtime {
    /// Whether an input method has grabbed the keyboard, and keys go to it now.
    pub(crate) fn has_receiving_grab(&self) -> bool {
        key_receiving_grab(self).is_some()
    }
}

/// If the keyboard of the input method's grab is gone, or none was there as it
/// grabbed, give it another one.
pub(crate) fn settle_input_method_grab_keyboard(runtime: &Runtime) {
    let Some(grab) = key_receiving_grab(runtime) else {
        return;
    };
    // SAFETY: the grab is live, as its destroy listener takes it out first. Its
    // keyboard is only compared.
    let current = unsafe { (*grab.as_ptr()).keyboard } as usize;
    if runtime.keyboard_at(current).is_none()
        && let Some(kb) = runtime.typed_on()
    {
        // SAFETY: a keyboard that is there is live.
        unsafe { resync_input_method_grab_keyboard(runtime, kb.as_ptr()) };
    }
}

/// The bound input-method grabbed the keyboard: it wants raw key events routed
/// to it (for its own hotkeys) rather than straight to the focused client.
/// Records the grab on
/// [`InputMethodEntry`](crate::runtime::InputMethodEntry)`::keyboard_grab`, sets
/// the seat's active keyboard on it so wlroots can send the keymap, and links
/// the grab's `destroy` listener. The key-forwarding in `on_key`/`on_modifiers`
/// consumes it (after the compositor's keybinding dispatch).
///
/// This is a **creation** signal: wlroots emits
/// `wlr_input_method_v2.events.grab_keyboard` with the freshly created
/// `wlr_input_method_keyboard_grab_v2*` as its `data`, so the grab is recovered
/// from `data`, not from `Bound`. The grab's own `destroy` is a per-object
/// lifecycle signal, so [`on_input_method_grab_destroy`] recovers the entry by
/// its stored registration address rather than from `data`.
unsafe extern "C" fn on_input_method_grab_keyboard<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener `on_new_input_method`
    // linked into this IME's `events.grab_keyboard`, whose `session` is the
    // `*const Session<'_, S>` paired with that instantiation. The signal carries
    // a live `*mut wlr_input_method_keyboard_grab_v2`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        // A null `data` here would be a wlroots protocol violation — creation
        // signals always carry the fresh object — so fail loudly in debug
        // rather than silently tracking nothing.
        debug_assert!(!data.is_null(), "grab_keyboard emitted with null data");
        let Some(grab) = NonNull::new(data.cast::<sys::wlr_input_method_keyboard_grab_v2>()) else {
            return;
        };
        // Hand the grab the keyboard that the user types on. That is the seat's, unless
        // it is one of the input method: with the keymap that it is told here it sets up
        // its own. wlroots' `set_keyboard` sends the keymap and wires the grab's own
        // keyboard listeners. Without a keyboard yet it gets the next one, by
        // `resync_input_method_grab_keyboard`, and with each key the one that it is on.
        //
        // Nor while the session is locked, where `set_keyboard` would tell of
        // the modifiers in a password; `on_session_unlock` calls it then.
        if !runtime.is_session_locked()
            && let Some(kb) = runtime.typed_on()
        {
            set_grab_keyboard(runtime, grab, kb);
        }
        // Linked on the grab's own `destroy`. No `alive` backstop: the grab
        // cannot be freed by anything other than the `destroy` this listener
        // watches (which clears the field from inside that emission), or when the
        // IME itself is destroyed — and then the grab is still alive as this
        // registration is dropped with the entry. Both are the "owner alive at
        // unlink" case a null `alive` asserts.
        let destroy = Registration::link_bare(
            &raw mut (*grab.as_ptr()).events.destroy,
            on_input_method_grab_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
        );
        if let Some(entry) = runtime.inner.input_method.borrow_mut().as_mut() {
            entry.keyboard_grab = Some(grab);
            entry.is_grab_bypassed = false;
            entry.keyboard_grab_destroy = Some(destroy);
            entry.grab_keys.clear();
        }
        // If no IME entry is tracked (which cannot happen: this signal is only
        // linked on the tracked IME's object), `destroy` drops here and unlinks
        // while the grab is still alive — sound, and it simply means the grab is
        // untracked.
    }
}

/// The input-method's keyboard grab is about to be freed. Clears
/// [`InputMethodEntry`](crate::runtime::InputMethodEntry)`::keyboard_grab` and
/// drops the grab's `destroy` registration, but only when the firing listener
/// (`l`) is the one this entry stored for its current grab — so a stale fire can
/// never clear a grab the entry has since re-acquired. Dropping the registration
/// from inside the grab's own destroy emission unlinks it safely, for the same
/// reason `on_text_input_destroy`'s eviction is sound.
unsafe extern "C" fn on_input_method_grab_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_input_method_grab_keyboard` into this grab's own
    // `events.destroy`; the grab is still live memory for this emission.
    // Identity comes from the stored registration's address, never from `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let key = l as usize;
        // The one that was last typed on.
        let kb = input_method_grab(runtime).map(|grab| (*grab.as_ptr()).keyboard as usize);
        if let Some(entry) = runtime.inner.input_method.borrow_mut().as_mut()
            && entry
                .keyboard_grab_destroy
                .as_ref()
                .is_some_and(|r| r.listener_addr() == key)
        {
            entry.keyboard_grab = None;
            // Drops the registration, unlinking this listener from inside the
            // grab's own destroy emission — the cursor has advanced past it.
            entry.keyboard_grab_destroy = None;
        } else {
            return;
        }
        // Whatever has the focus missed those that the grab was told of.
        match kb.and_then(|kb| runtime.keyboard_at(kb)) {
            Some(kb) => runtime.queue_modifiers(runtime.modifiers_of(kb)),
            None => runtime.repeat_modifiers(),
        }
    }
}

/// A text-input requested `enable` (relay decision #5). If the text-input is on
/// the surface that currently holds keyboard focus *and* an input-method is
/// bound, activate that method for this text-input and forward the text-input's
/// `current` surrounding-text / content-type, finishing with `done`. If no
/// input-method is bound, or this text-input is not the focused one, the handler
/// does nothing — the two "half-satisfied" states the relay must tolerate.
///
/// The `wlr_text_input_v3` is recovered from [`BoundKind::TextInput`], not from the
/// signal `data`: wlroots 0.20 emits `wlr_text_input_v3.events.enable` with a
/// **null** `data` argument (the same per-object null-data convention
/// `wlr_surface.events.map`/`.unmap` follow — see [`on_toplevel_map`]), so a
/// callback reading the object out of `data` would recover nothing and
/// early-`return` on every real fire. `on_new_text_input` linked this listener
/// with [`Registration::link_text_input`], which set `BoundKind::TextInput` to the
/// firing text-input.
unsafe extern "C" fn on_text_input_enable<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_text_input` into this text-input's own
    // `events.enable`; the `Bound` behind `l` carries the `*const Session<S>`
    // paired with this instantiation and the `*mut wlr_text_input_v3` this
    // listener was linked for. wlroots emits `events.enable` with null `data`,
    // so the object comes from `Bound`; it is live for this emission and only
    // dereferenced, never freed, within this call.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let BoundKind::TextInput(ti) = (*bound).kind else {
            return;
        };
        let ti = ti.as_ptr();
        let Some(seat) = runtime.seat_ptr() else {
            return;
        };
        // A second barrier, as one of a lock screen's does not get to know its
        // surface: see `EnteredTextInput::send_enter`.
        if runtime.is_session_locked() {
            return;
        }
        // Only the text-input sitting on the surface that currently holds
        // keyboard focus may drive activation. A field read on two live objects.
        if (*ti).focused_surface != (*seat.as_ptr()).keyboard_state.focused_surface {
            return;
        }
        // Resolve the session before recording focus: if the slot emptied,
        // the handler no-ops without leaving `focused_text_input` pointing at
        // a text-input no session exists for. Unreachable today (the slot is
        // live per the entry check below, and nothing runs between), but the
        // order keeps the state consistent if it is ever reached.
        let Some(activation) = crate::runtime::ImeActivation::of(runtime) else {
            return;
        };
        let was_bypassed = {
            let mut im = runtime.inner.input_method.borrow_mut();
            let Some(entry) = im.as_mut() else {
                // Focused, but no input-method is bound: nothing to activate.
                return;
            };
            // Record which text-input is driving activation, by its map key, so the
            // text-input destroy handler can clear this back-reference. `ti` fired a
            // listener `on_new_text_input` linked, so it is in the map; the key is
            // `Some`. The borrow ends with this block, before any emit.
            entry.focused_text_input = runtime.text_input_key_for(ti);
            std::mem::take(&mut entry.is_grab_bypassed)
        };
        // Payloads come from the committed text-input snapshot (the M8-1
        // readers); the feature gates stay on the live text-input, which the
        // snapshots deliberately do not carry.
        // SAFETY: `ti` is the live text-input checked above; reading
        // `current.features` is a field read, and the snapshot copies out.
        let features = (*ti).current.features;
        let snap = runtime.committed_text_input_state();
        activation.send_activate();
        if let Some(ref state) = snap {
            activation.send_text_input_state(state, features);
        }
        activation.finish();
        if was_bypassed {
            // Those that went past its grab were told to the focus only.
            runtime.repeat_modifiers();
        }
    }
}

/// An already-active text-input `commit`ted new `current` state: re-forward the
/// post-diff surrounding-text / content-type / change-cause to the bound
/// input-method and `done`, but only while this text-input is the one currently
/// driving the IME.
///
/// The `wlr_text_input_v3` is recovered from [`BoundKind::TextInput`], not from the
/// signal `data`: wlroots 0.20 emits `wlr_text_input_v3.events.commit` with a
/// **null** `data` argument (the null-data convention [`on_toplevel_map`]
/// documents), so the object comes from the `Bound` this listener was linked
/// with by [`Registration::link_text_input`], exactly as `on_text_input_enable`
/// reads it.
unsafe extern "C" fn on_text_input_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_text_input` into this text-input's own
    // `events.commit`; the `Bound` behind `l` carries the `*const Session<S>`
    // paired with this instantiation and the `*mut wlr_text_input_v3` this
    // listener was linked for. wlroots emits `events.commit` with null `data`,
    // so the object comes from `Bound`; it is live for this emission and only
    // dereferenced, never freed, within this call.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let BoundKind::TextInput(ti) = (*bound).kind else {
            return;
        };
        let ti = ti.as_ptr();
        // SAFETY: `ti` is the live text-input recovered above; a field read.
        let features = (*ti).current.features;
        let key = runtime.text_input_key_for(ti);
        {
            let im = runtime.inner.input_method.borrow();
            let Some(entry) = im.as_ref() else {
                // No input-method is bound: nothing to forward to.
                return;
            };
            // Only re-forward when this text-input is the one currently driving the
            // IME. A commit from any other text-input is ignored.
            if entry.focused_text_input != key {
                return;
            }
        }
        // Borrow released before any emit below. Payloads come from the
        // committed text-input snapshot; the feature gates stay on the live
        // text-input, as in `on_text_input_enable`.
        let snap = runtime.committed_text_input_state();
        let Some(activation) = crate::runtime::ImeActivation::of(runtime) else {
            return;
        };
        if let Some(ref state) = snap {
            activation.send_text_input_state(state, features);
            // The change-cause is a plain enum value on `current`, not feature-gated;
            // wlroots defaults it to `INPUT_CHANGE` (0) when the client sends no
            // cause. Forward it verbatim; the compositor never interprets it.
            activation.send_change_cause(state.text_change_cause);
        }
        activation.finish();
        // The commit may have moved the cursor rectangle the popups sit
        // against: ask the compositor to re-place every tracked popup, one
        // event each, after the relay above has settled. Keys are copied out
        // and the borrow released before emitting — a handler that reaches
        // back into the popup table on the event must not deadlock on a
        // still-held borrow — and no borrow crosses the FFI sends above or
        // the emits below. Nothing is emitted when no popup is tracked.
        let popups: Vec<usize> = runtime
            .inner
            .input_method_popups
            .borrow()
            .keys()
            .copied()
            .collect();
        if !popups.is_empty() {
            let deliver = (*session).deliver;
            for key in popups {
                (*session).dispatcher.emit(
                    &*session,
                    Event::InputMethodPopupRepositioned(crate::InputPopupSurfaceId(key)),
                    deliver,
                );
            }
        }
    }
}

/// A text-input requested `disable` — the inverse of `enable`. If this
/// text-input is the one currently driving the bound input-method, deactivate
/// the IME: `wlr_input_method_v2_send_deactivate` + `send_done`, then clear
/// `focused_text_input` so [`Runtime::input_method_active`] reads false. A
/// `disable` from any other text-input is ignored.
///
/// This mirrors the leave-triggered deactivate in
/// [`Runtime::relay_keyboard_focus`] — same deactivate, done, clear sequence.
///
/// The `wlr_text_input_v3` is recovered from [`BoundKind::TextInput`], not from the
/// signal `data`: wlroots 0.20 emits `wlr_text_input_v3.events.disable` with a
/// **null** `data` argument (the null-data convention [`on_toplevel_map`]
/// documents), so the object comes from the `Bound` this listener was linked
/// with by [`Registration::link_text_input`], exactly as `on_text_input_enable`
/// reads it.
unsafe extern "C" fn on_text_input_disable<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_text_input` into this text-input's own
    // `events.disable`; the `Bound` behind `l` carries the `*const Session<S>`
    // paired with this instantiation and the `*mut wlr_text_input_v3` this
    // listener was linked for. wlroots emits `events.disable` with null `data`,
    // so the object comes from `Bound`; it is live for this emission and only
    // dereferenced, never freed, within this call.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let BoundKind::TextInput(ti) = (*bound).kind else {
            return;
        };
        let ti = ti.as_ptr();
        let key = runtime.text_input_key_for(ti);
        {
            let mut im = runtime.inner.input_method.borrow_mut();
            let Some(entry) = im.as_mut() else {
                // No input-method is bound: nothing to deactivate.
                return;
            };
            // Only the text-input currently driving the IME may deactivate it. A
            // `disable` from any other text-input is ignored.
            if entry.focused_text_input != key {
                return;
            }
            // Clear before emitting: the borrow must end before the sends
            // below, and the wire order (deactivate, done) is unchanged.
            entry.focused_text_input = None;
        }
        // The entry existed a moment ago and nothing runs between, so the
        // session resolves; a stale miss no-ops.
        if let Some(activation) = crate::runtime::ImeActivation::of(runtime) {
            activation.deactivate();
        }
        // The deactivate above has settled: tell the compositor the IME
        // deactivated, so it can hide whatever overlay the committed state
        // was showing. The event carries no payload — a deactivate names no
        // generation — and no borrow is held here (the table borrow ended
        // with the block above; the token holds none), so emitting cannot
        // deadlock a handler that reads the tables back.
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::InputMethodDeactivated, deliver);
    }
}

/// The input-method `commit`ted (relay decision #5, reverse direction). Relays
/// the input-method's newly-committed `current` state — preedit string, commit
/// string, and delete-surrounding-text, each forwarded only when populated —
/// back to the application text-input the input-method's `focused_text_input`
/// names, then finishes with `done`. If no input-method is bound, if it has no
/// focused text-input, or if that text-input's entry is gone, the handler does
/// nothing: the input-method committed with nothing on the receiving end.
///
/// The compositor does not interpret the committed text; it relays each field
/// faithfully to the text-input, exactly as the input-method produced it.
///
/// The `wlr_input_method_v2` is recovered from [`BoundKind::InputMethod`], not from
/// the signal `data`: wlroots 0.20 emits `wlr_input_method_v2.events.commit`
/// with a **null** `data` argument (the same per-object null-data convention
/// `wlr_surface.events.map`/`.unmap` follow — see [`on_toplevel_map`]), so a
/// callback reading the object out of `data` would recover nothing and
/// early-`return`. `on_new_input_method` linked this listener with
/// [`Registration::link_input_method`], which set `BoundKind::InputMethod` to the
/// tracked input-method; only one is ever bound, so it is `focused_text_input`'s
/// owner too.
///
/// `wlr_text_input_v3_send_done` takes only the text-input: wlroots reads and
/// advances the text-input's own `current_serial` internally, so no serial is
/// passed here.
unsafe extern "C" fn on_input_method_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input_method` into this input-method's own
    // `events.commit`; the `Bound` behind `l` carries the `*const Session<S>`
    // paired with this instantiation and the `*mut wlr_input_method_v2` this
    // listener was linked for. wlroots emits `events.commit` with null `data`,
    // so the object comes from `Bound`; it is live for this emission and only
    // dereferenced, never freed, within this call.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let BoundKind::InputMethod(im) = (*bound).kind else {
            return;
        };
        // Nobody but the user writes a password, and the lock took the focus from
        // the text-input that this was for.
        if runtime.is_session_locked() {
            return;
        }
        // Resolve the receiving text-input's key while holding the tables,
        // then release both borrows before emitting: no borrow crosses the
        // FFI sends below.
        let key = {
            let im_ref = runtime.inner.input_method.borrow();
            let Some(entry) = im_ref.as_ref() else {
                // No input-method is bound: nothing to relay to.
                return;
            };
            let Some(key) = entry.focused_text_input else {
                // The input-method committed with no focused text-input.
                return;
            };
            if !runtime.inner.text_inputs.borrow().contains_key(&key) {
                // The focused text-input's entry is gone.
                return;
            }
            key
        };
        // SAFETY: `im` is the live committing input-method recovered from
        // `Bound` above; `current` is the inline state it just committed —
        // copied out here into the snapshot, never freed.
        let snap = crate::runtime::CommittedImeState::from_state(&(*im.as_ptr()).current);
        let Some(entered) = crate::runtime::EnteredTextInput::of(runtime, key) else {
            return;
        };
        // Forward each field only when the input-method populated it. A
        // staged-but-null pointer reads as `None` in the snapshot and is
        // skipped; an empty string is `Some("")` and still goes out.
        if let Some(ref preedit) = snap.preedit {
            entered.send_preedit(preedit);
        }
        if let Some(ref text) = snap.commit_text {
            entered.send_commit(text);
        }
        if snap.delete_before != 0 || snap.delete_after != 0 {
            entered.send_delete(snap.delete_before, snap.delete_after);
        }
        // The serial is minted for a later generation-ordering use; discarded here.
        let _serial = entered.finish();
        // The relay above has settled: tell the compositor the IME committed,
        // so it can read the fresh generation via `committed_ime_state()`.
        // The event carries no payload — owned snapshot strings cannot ride
        // the `Copy` event — and no borrow is held here (the table borrows
        // were released with `key` above; the token holds none), so emitting
        // cannot deadlock a handler that reads the tables back.
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::InputMethodCommitted, deliver);
    }
}

/// Whether a `cursor-shape-v1` request coming from `seat_client` is entitled
/// to name the shared cursor image: only the client that currently holds
/// `seat`'s *pointer* focus is.
///
/// A null `seat_client` (which wlroots does not produce, but which a
/// zero-initialised event would) is never entitled, and never compares equal
/// to a null `focused_client` — "nobody has pointer focus" must not read as
/// "everybody does".
///
/// # Safety
///
/// `seat` must be a live `wlr_seat`. `seat_client` is only compared, never
/// dereferenced, so it may be any value.
unsafe fn shape_request_is_focused(
    seat: *mut sys::wlr_seat,
    seat_client: *mut sys::wlr_seat_client,
) -> bool {
    if seat_client.is_null() {
        return false;
    }
    // SAFETY: `seat` is live per this function's contract, and
    // `pointer_state` is an inline field of it.
    unsafe { (*seat).pointer_state.focused_client == seat_client }
}

/// wlroots' pointer focus moved to a different surface (or to none).
///
/// This is what makes a named cursor shape self-limiting: the shape a client
/// set through `cursor-shape-v1` applies only while that client is under the
/// pointer, so the moment focus moves the crate drops it and restores the
/// default image. Without this every consumer would have to hit-test its own
/// model geometry on every motion to work out when to un-set a shape.
///
/// A client disconnecting is covered by the same hook: wlroots clears pointer
/// focus while tearing that client's surfaces down, which emits this signal
/// with a null `new_surface`.
unsafe extern "C" fn on_pointer_focus_change<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_seat.pointer_state.events.focus_change`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_seat_pointer_focus_change_event`, valid only
    // for this call; only its two surface pointers are read, and they are
    // compared rather than dereferenced (either may legitimately be null).
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_seat_pointer_focus_change_event>();
        if (*event).old_surface == (*event).new_surface {
            return;
        }
        (*session).runtime.reset_named_cursor();
    }
}

/// A client asked to change the cursor image via
/// `wp_cursor_shape_device_v1.set_shape`.
unsafe extern "C" fn on_request_set_shape<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_cursor_shape_manager_v1.events.request_set_shape`, whose `session`
    // is the `*const Session<'_, S>` paired with this instantiation. The
    // signal carries a live
    // `*mut wlr_cursor_shape_manager_v1_request_set_shape_event`, valid only
    // for this call — every field is copied out before it returns.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_cursor_shape_manager_v1_request_set_shape_event>();

        // The security gate wlroots leaves to the compositor: any client
        // bound to the cursor-shape global can send `set_shape`, including
        // one with no surface on screen at all, so a request from a client
        // that does not currently hold the seat's pointer focus is dropped
        // here rather than handed to the handler. This is the check
        // `wlr_cursor_shape_manager_v1`'s own doc asks for when it says to
        // handle the event "in the same way as
        // `wlr_seat.events.request_set_cursor`" (whose canonical
        // implementation compares `event->seat_client` against
        // `seat->pointer_state.focused_client`), and doing it in the crate
        // is what lets every handler honour a delivered request
        // unconditionally.
        //
        // Dropped silently: this crate binds no Rust-side logging symbol
        // (see `Runtime::apply_cursor`), and an unfocused client naming the
        // cursor is ordinary racing traffic, not an error — the same reason
        // the unrecognised-shape arm below simply returns.
        let seat = (*session).runtime.seat_ptr();
        let focused = match seat {
            // SAFETY: `seat_ptr` hands back this runtime's own live
            // `wlr_seat`, owned by the display, which outlives this
            // callback; `pointer_state` is an inline field of it.
            Some(seat) => shape_request_is_focused(seat.as_ptr(), (*event).seat_client),
            // No seat at all: nothing holds pointer focus, so nothing is
            // entitled to name the cursor.
            None => false,
        };
        if !focused {
            return;
        }

        let device = match (*event).device_type {
            sys::wlr_cursor_shape_manager_v1_device_type::WLR_CURSOR_SHAPE_MANAGER_V1_DEVICE_TYPE_TABLET_TOOL => {
                crate::CursorShapeDevice::TabletTool
            }
            _ => crate::CursorShapeDevice::Pointer,
        };
        let serial = (*event).serial;
        // An unrecognised wire shape is dropped rather than guessed at — see
        // `CursorShape::from_raw`'s own doc; wlroots validates the client's
        // wire value before ever emitting this signal, so this is not
        // expected to happen in practice.
        let Some(shape) = crate::CursorShape::from_raw((*event).shape) else {
            return;
        };

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::RequestSetShape(device, serial, shape),
            deliver,
        );
    }
}

/// A client asked, via `xdg_activation_v1.activate`, that a surface be given
/// focus.
unsafe extern "C" fn on_request_activate<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_xdg_activation_v1.events.request_activate`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_xdg_activation_v1_request_activate_event`,
    // valid only for this call; both `event.surface` and (if non-null)
    // `event.token.surface` are live `wlr_surface`s for the same reason. The
    // `token` field itself may be null per wlroots' own `wlr_xdg_activation_v1`
    // header doc (a `request_activate` can be delivered with no matching
    // token, e.g. an unconditional activation), so it is null-checked before
    // any field of it is read.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_xdg_activation_v1_request_activate_event>();

        let target = if (*event).surface.is_null() {
            None
        } else {
            toplevel_id_of_surface((*event).surface)
        };

        let token_ptr = (*event).token;
        let token = if token_ptr.is_null() {
            crate::ActivationToken {
                serial: 0,
                has_seat: false,
                requesting_toplevel: None,
            }
        } else {
            let surface = (*token_ptr).surface;
            crate::ActivationToken {
                serial: (*token_ptr).serial,
                has_seat: !(*token_ptr).seat.is_null(),
                requesting_toplevel: if surface.is_null() {
                    None
                } else {
                    toplevel_id_of_surface(surface)
                },
            }
        };

        let deliver = (*session).deliver;
        crate::xdg_activation::while_redeeming(token_ptr, || {
            (*session)
                .dispatcher
                .emit(&*session, Event::RequestActivate(target, token), deliver);
        });
    }
}

/// A client asked, via `xdg_system_bell_v1.ring`, that the compositor ring the
/// system bell.
unsafe extern "C" fn on_system_bell_ring<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_xdg_system_bell_v1.events.ring`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_xdg_system_bell_v1_ring_event` valid only for
    // this call; its `surface` may be null (the header documents it as
    // optional) and is resolved to an id before the pointer goes stale.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_xdg_system_bell_v1_ring_event>();
        if event.is_null() {
            return;
        }

        let surface = (*event).surface;
        let surface = if surface.is_null() {
            None
        } else {
            crate::id::find_surface_id(&raw const (*surface).addons).map(crate::SurfaceId)
        };

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SystemBellRing(surface), deliver);
    }
}

/// A client committed a batch of `ext_workspace_v1` requests.
unsafe extern "C" fn on_workspace_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_ext_workspace_manager_v1.events.commit`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_ext_workspace_v1_commit_event` valid only for
    // this call; `collect_requests` copies its list out before the emission
    // returns, because wlroots frees the list immediately afterwards.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_ext_workspace_v1_commit_event>();
        if event.is_null() {
            return;
        }
        let requests = crate::ext_workspace::collect_requests((*event).requests);
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::WorkspaceCommit(requests), deliver);
    }
}

/// A sandbox client committed a `wp_security_context_v1`.
unsafe extern "C" fn on_security_context_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_security_context_manager_v1.events.commit`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_security_context_v1_commit_event` valid only for
    // this call; the state pointer it holds is copied out before the emission
    // returns, because the context that owns it dies with its client. The
    // event's `parent_client` (the sandbox-engine connection that committed)
    // is stored opaquely alongside for the same reason — see
    // `SecurityContext::committing_client`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_security_context_v1_commit_event>();
        if event.is_null() {
            return;
        }
        let state = (*event).state;
        if state.is_null() {
            return;
        }
        let committer = NonNull::new((*event).parent_client);
        let context = crate::security_context::snapshot(state, committer);
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SecurityContextCommitted(context), deliver);
    }
}

/// Recover the [`ToplevelId`] a live `wlr_xdg_toplevel` carries on its base
/// surface's id addon.
///
/// Manager-scoped signals (`xdg-toplevel-icon-v1`, `xdg-toplevel-tag-v1`)
/// carry a bare `wlr_xdg_toplevel` rather than being linked per toplevel, so
/// `BoundKind::Toplevel` is not available to them the way it is for the
/// `wlr_xdg_toplevel.events.*` listeners. This walks to the id the same way
/// `toplevel_id_of_surface` reads it, popup-filter included.
///
/// # Safety
///
/// `toplevel` must be a live `wlr_xdg_toplevel`; a live one always has a
/// non-null `base` and `base->surface`, both set once at role creation.
unsafe fn toplevel_id_of_toplevel(toplevel: *mut sys::wlr_xdg_toplevel) -> Option<ToplevelId> {
    // SAFETY: the caller guarantees the toplevel is live.
    unsafe {
        let base = (*toplevel).base;
        if base.is_null() {
            return None;
        }
        let surface = (*base).surface;
        if surface.is_null() {
            return None;
        }
        toplevel_id_of_surface(surface)
    }
}

/// A client assigned or cleared a toplevel's icon via
/// `xdg_toplevel_icon_manager_v1.set_icon`.
///
/// The icon is reference-counted and the event's pointer is valid only for this
/// emission, so this takes its own reference with
/// `wlr_xdg_toplevel_icon_v1_ref` and hands that ownership to the handler as an
/// owned [`ToplevelIcon`].
unsafe extern "C" fn on_toplevel_icon_changed<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_xdg_toplevel_icon_manager_v1.events.set_icon`, whose `session` is
    // the `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_xdg_toplevel_icon_manager_v1_set_icon_event`
    // valid only for this call; its `icon` is documented as nullable and its
    // `toplevel` is a live toplevel.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_xdg_toplevel_icon_manager_v1_set_icon_event>();
        if event.is_null() {
            return;
        }
        let toplevel = (*event).toplevel;
        if toplevel.is_null() {
            return;
        }
        let Some(id) = toplevel_id_of_toplevel(toplevel) else {
            return;
        };
        let icon = (*event).icon;
        let icon = if icon.is_null() {
            None
        } else {
            // SAFETY: the event's icon is live for this call; `ref` takes a
            // reference and returns the same pointer, whose ownership the
            // handle below takes.
            let referenced = sys::wlr_xdg_toplevel_icon_v1_ref(icon);
            NonNull::new(referenced).map(|raw| ToplevelIcon::from_raw(raw))
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::ToplevelIconChanged(id, icon), deliver);
    }
}

/// The shared body of `on_toplevel_tag_changed` and
/// `on_toplevel_description_changed`.
///
/// The two signals differ only in event type, in which string field they
/// carry, and in which `Event` variant they become — everything else (the
/// null-event drop, the toplevel resolution, the id lookup miss, the copy-out
/// at emission time, the emit) is identical. The callbacks cast their own
/// event type and hand it over with accessors for the two fields that differ,
/// so a fix to the shared discipline lands once.
///
/// # Safety
///
/// `session` must be the `*const Session<'_, S>` for this run, `event` must
/// be null or a live event of `E` valid for this call, and the two accessors
/// must read only their own field out of it.
unsafe fn on_toplevel_tag_event<S: Handlers, E>(
    session: *const Session<'_, S>,
    event: *mut E,
    toplevel_of: impl FnOnce(*mut E) -> *mut sys::wlr_xdg_toplevel,
    text_of: impl FnOnce(*mut E) -> *const std::ffi::c_char,
    wrap: impl FnOnce(ToplevelId, Option<String>) -> Event,
) {
    // SAFETY: the caller guarantees `session` names the live run and `event`
    // is either null (checked first) or live for this call; the string is
    // copied out before the emission returns.
    unsafe {
        if event.is_null() {
            return;
        }
        let toplevel = toplevel_of(event);
        if toplevel.is_null() {
            return;
        }
        let Some(id) = toplevel_id_of_toplevel(toplevel) else {
            return;
        };
        let text = copy_nullable_string(text_of(event));
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, wrap(id, text), deliver);
    }
}

/// A client set a toplevel's persistence tag via
/// `xdg_toplevel_tag_manager_v1.set_toplevel_tag`.
unsafe extern "C" fn on_toplevel_tag_changed<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_toplevel_icon_changed`, against
    // `wlr_xdg_toplevel_tag_manager_v1.events.set_tag` and its `set_tag_event`.
    // The `tag` string is valid only for this call and is copied out by the
    // shared helper.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_xdg_toplevel_tag_manager_v1_set_tag_event>();
        on_toplevel_tag_event(
            session,
            event,
            |e| (*e).toplevel,
            |e| (*e).tag,
            Event::ToplevelTagChanged,
        );
    }
}

/// A client set a toplevel's description via
/// `xdg_toplevel_tag_manager_v1.set_toplevel_description`.
unsafe extern "C" fn on_toplevel_description_changed<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_toplevel_icon_changed`, against
    // `wlr_xdg_toplevel_tag_manager_v1.events.set_description` and its
    // `set_description_event`. The `description` string is valid only for this
    // call and is copied out by the shared helper.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_xdg_toplevel_tag_manager_v1_set_description_event>();
        on_toplevel_tag_event(
            session,
            event,
            |e| (*e).toplevel,
            |e| (*e).description,
            Event::ToplevelDescriptionChanged,
        );
    }
}

/// A `gamma-control-v1` client set a gamma ramp for an output. Notification
/// only — see [`crate::OutputHandler::gamma_control_changed`]'s own doc for
/// why: the scene this manager was wired into
/// ([`crate::Runtime::create_gamma_control_manager`]) has already applied the
/// ramp, or signalled `failed`, by the time this listener runs.
unsafe extern "C" fn on_gamma_control_set_gamma<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_gamma_control_manager_v1.events.set_gamma`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_gamma_control_manager_v1_set_gamma_event`,
    // valid only for this call, whose `output` is a live `wlr_output` with an
    // initialised addon set (every output this crate's `on_new_output`
    // announces gets one attached immediately).
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_gamma_control_manager_v1_set_gamma_event>();
        let output = (*event).output;
        if output.is_null() {
            return;
        }
        let id = OutputId(ensure_id_raw(&raw mut (*output).addons));

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::GammaControlChanged(id), deliver);
    }
}

/// A client requested an output power mode: snapshot the output id plus the
/// mode, then emit. Both are owned scalars, so nothing borrowed crosses
/// into deferred delivery. An unrecognised mode misses (is ignored) rather
/// than aborting: it names a request, and unknown requests are not acted on.
unsafe extern "C" fn on_output_power_set_mode<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_output_power_manager_v1.events.set_mode`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_output_power_v1_set_mode_event`, valid only
    // for this call, whose `output` is a live `wlr_output` with an
    // initialised addon set (every output this crate's `on_new_output`
    // announces gets one attached immediately).
    unsafe {
        // wlroots always passes a valid listener; this is hardening so a
        // spurious null degrades to a dropped event instead of an abort in
        // an extern C frame.
        if l.is_null() {
            return;
        }
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_output_power_v1_set_mode_event>();
        if event.is_null() || (*event).output.is_null() {
            return;
        }
        let id = OutputId(ensure_id_raw(&raw mut (*(*event).output).addons));
        let mode = PowerMode::from_raw((*event).mode.0);

        let deliver = (*session).deliver;
        if let Some(mode) = mode {
            (*session).dispatcher.emit(
                &*session,
                Event::OutputPowerModeRequested(id, mode),
                deliver,
            );
        }
    }
}

/// A constraint's region changed. wlroots keeps `constraint->region` current,
/// so there is nothing to store — but if the *active* constraint's region just
/// moved off the cursor, the confine invariant (cursor inside the region) is
/// broken, and every future motion's `wlr_region_confine` would return `false`
/// and wedge the pointer. A client can trigger exactly that. So when the
/// constraint whose region changed is the active one, re-anchor the cursor back
/// into the region immediately, restoring the invariant the moment it could
/// break.
///
/// Once the region has settled, the commit is announced to the compositor
/// (`Event::PointerConstraintCommitted`) — for the committing constraint
/// whether or not it is the active one, since confinement is only one use of
/// the committed state.
///
/// The constraint is identified from the firing listener `l` — matched against
/// each entry's own `set_region` `Registration` — never from the signal `data`,
/// the same discipline the destroy handler uses.
unsafe extern "C" fn on_pointer_constraint_set_region<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_pointer_constraint` into a live constraint's
    // `events.set_region`; the constraint is live for this emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;

        // Which constraint fired? Match `l` against each entry's `set_region`
        // listener address (the map is keyed by the *destroy* listener, so a
        // scan is needed here).
        let key = l as usize;
        let constraint = {
            let map = (*session).pointer_constraints.borrow();
            map.values()
                .find(|entry| entry._set_region.listener_addr() == key)
                .map(|entry| entry.constraint)
        };

        let Some(constraint) = constraint else {
            // Provably dead by eviction ordering, not a silent drop: entries
            // enter the map in `on_new_pointer_constraint` (which links both
            // listeners before inserting, with no emission in between) and
            // leave it only in `on_pointer_constraint_destroy` — which drops
            // the entry, and so unlinks this very `set_region` listener, as
            // part of removing it. A `set_region` emission can therefore only
            // fire while its entry is still mapped, so the scan cannot miss.
            // `debug_assert!`, not `unreachable!`: a misprediction here must
            // never abort a release compositor out of an `extern "C"` frame;
            // it drops the commit instead. Never fabricate an id from the
            // raw address here — a miss names nothing resolvable.
            debug_assert!(false, "set_region fired with no mapped constraint");
            return;
        };
        if runtime.active_constraint() == Some(constraint) {
            // Restore the confine invariant. If the cursor moved, re-notify the
            // surface under its new position so pointer focus stays correct.
            //
            // Through `pointer_motion_to_focus`, not `enter_surface_under_cursor`
            // directly, so a re-anchor that happens while a button is held obeys
            // the implicit grab like any other motion. Routing it is trivially
            // correct rather than merely safe: a confine re-anchor lands inside
            // the constrained surface's own region, and a constraint only
            // activates on the focused surface, so the surface under the cursor
            // *is* the grabbed one either way — the only difference is that the
            // client now gets coordinates on the same delta model as every other
            // motion of the gesture, instead of a one-off leaf-relative pair.
            if let Some((x, y)) = runtime.reanchor_cursor_into_region(constraint) {
                let frame = PointerFrame::of(runtime);
                pointer_motion_to_focus(session, &frame, x, y, 0);
                frame.finish();
            }
        }

        // The commit settled above (or needed no settling when the committing
        // constraint is not the active one); announce which constraint it was.
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::PointerConstraintCommitted(ConstraintId(constraint.as_ptr() as usize)),
            deliver,
        );
    }
}

/// The pointer constraint is about to be freed. Removes this constraint's entry
/// from `Session::pointer_constraints` — keyed by the firing listener's own
/// address (`l`), NOT the signal `data` — which drops and so unlinks its two
/// listeners together, sound for the same reason `on_idle_inhibitor_destroy`
/// unlinking itself is: `wl_signal_emit_mutable` has already advanced its
/// cursor past this listener before the callback runs. If the constraint being
/// destroyed is the one recorded in
/// [`RuntimeInner::active_constraint`](crate::runtime::RuntimeInner), clears it
/// so enforcement stops — comparing against the constraint captured in the
/// removed entry, never against the destroy signal's `data`.
unsafe extern "C" fn on_pointer_constraint_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_pointer_constraint` into this constraint's own
    // `events.destroy`; the constraint is still live memory for this emission.
    // Identity comes from `l` — the address of this handler's own listener,
    // under which `on_new_pointer_constraint` keyed the entry — never from the
    // signal `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let key = l as usize;
        let removed = (*session).pointer_constraints.borrow_mut().remove(&key);
        if let Some(entry) = &removed
            && runtime.active_constraint() == Some(entry.constraint)
        {
            runtime.inner.active_constraint.set(None);
        }
        drop(removed);
    }
}

/// A client requested that its `zwlr_output_manager_v1` configuration be
/// **applied**. Handled fully synchronously here: each head is committed and,
/// on success, positioned, the client is told `succeeded` xor `failed`, the
/// configuration is destroyed (the compositor owns it), and — on overall
/// success only — the handler is notified with owned [`AppliedHead`] data.
///
/// See [`handle_output_configuration`] for the shared mechanics; this is the
/// `apply` half.
unsafe extern "C" fn on_output_manager_apply<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_output_manager_v1.events.apply`, whose `session` is the paired
    // `*const Session<'_, S>`. The signal carries a live, non-null
    // `*mut wlr_output_configuration_v1` the compositor now owns.
    unsafe { handle_output_configuration::<S>(l, data, true) };
}

/// A client requested that its `zwlr_output_manager_v1` configuration be
/// **tested** (checked for validity without being applied). Same mechanics as
/// [`on_output_manager_apply`] but using `wlr_output_test_state` instead of
/// `wlr_output_commit_state`, applying no position, and notifying no handler —
/// a test changes nothing.
unsafe extern "C" fn on_output_manager_test<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_output_manager_apply`, for the `test` signal.
    unsafe { handle_output_configuration::<S>(l, data, false) };
}

/// Build a fresh `wlr_output_state` from a head, run either a `test` or a
/// `commit` of that state against the head's output, finish the state on EVERY
/// path, and report whether the operation succeeded (a null output is a
/// failure). This is the per-head scaffold `Output::commit` uses — MaybeUninit
/// → `wlr_output_state_init` → head-state apply → test/commit →
/// `wlr_output_state_finish`.
///
/// # Safety
///
/// `head` must be a live `wlr_output_head_v1`; its `state.output`, when
/// non-null, must be a live `wlr_output`.
unsafe fn run_head_state(head: *mut sys::wlr_output_head_v1, commit: bool) -> bool {
    unsafe {
        let output = (*head).state.output;
        if output.is_null() {
            return false;
        }
        let mut st = std::mem::MaybeUninit::<sys::wlr_output_state>::uninit();
        sys::wlr_output_state_init(st.as_mut_ptr());
        let mut st = st.assume_init();
        sys::wlr_output_head_v1_state_apply(&raw const (*head).state, &raw mut st);
        let ok = if commit {
            sys::wlr_output_commit_state(output, &raw const st)
        } else {
            sys::wlr_output_test_state(output, &raw const st)
        };
        sys::wlr_output_state_finish(&raw mut st);
        ok
    }
}

/// The shared body of the `apply`/`test` handlers.
///
/// `apply` selects between committing (`true`) and only testing (`false`) each
/// head's state. The whole thing is synchronous — the borrowed
/// `wlr_output_configuration_v1` is never routed through the deferred [`Event`]
/// queue, because wlroots frees it the moment this returns and a deferred
/// delivery would dereference freed memory. Only owned [`AppliedHead`] values
/// cross into the (possibly deferred) handler notification.
///
/// # Safety
///
/// `l` must be a live `apply`/`test` listener whose `Bound::session` is a
/// `*const Session<'_, S>`; `data` is the `*mut wlr_output_configuration_v1`
/// wlroots passes, which the compositor owns and this function destroys exactly
/// once on every path.
unsafe fn handle_output_configuration<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
    apply: bool,
) {
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;

        // The signal data is documented non-null, but guard anyway — with no
        // config there is nothing to reply to or destroy.
        let Some(config) = NonNull::new(data.cast::<sys::wlr_output_configuration_v1>()) else {
            return;
        };

        // Collect the head pointers FIRST, before touching any wlroots call
        // that could dispatch or free, exactly as `Output::modes` does. Each
        // `wlr_output_head_v1` is linked through its own `link` field.
        let heads: Vec<*mut sys::wlr_output_head_v1> = sys::wl_list_for_each!(
            &raw mut (*config.as_ptr()).heads,
            sys::wlr_output_head_v1,
            link
        )
        .collect();

        let mut all_ok = true;
        // Owned resulting state, built only on the apply path and only used if
        // every head committed. No borrowed pointer is retained.
        let mut applied: Vec<AppliedHead> = Vec::new();

        if apply {
            // Two-phase apply: TEST every head first, and only if EVERY test
            // passes do we begin committing. On any test failure nothing is
            // committed and the reply is `failed`.
            //
            // The guarantee this gives is validation-before-commit, not true
            // atomicity. wlroots commits one output at a time and offers no way
            // to roll a committed output back, so if a later head's *commit*
            // fails after an earlier head's commit already succeeded, the
            // earlier output stays reconfigured even though the reply becomes
            // `failed`. Pre-testing every head makes that window small — a
            // commit that its own test just passed almost always succeeds — but
            // it cannot be closed here.
            for &head in &heads {
                if !run_head_state(head, false) {
                    all_ok = false;
                    break;
                }
            }

            if all_ok {
                for &head in &heads {
                    // Each head tested OK above; committing the identical state
                    // is expected to succeed. If one still fails, record it —
                    // the reply below becomes `failed`.
                    if !run_head_state(head, true) {
                        all_ok = false;
                        continue;
                    }

                    // `state_apply` does not place the output — do it manually
                    // from the head's requested position, resolving the
                    // output's id through its addon set (attached when wlroots
                    // announced it).
                    let output = (*head).state.output;
                    let x = (*head).state.x;
                    let y = (*head).state.y;
                    let id = OutputId(ensure_id_raw(&raw mut (*output).addons));
                    if !(*output).enabled && runtime.is_out_of_layout(id) {
                        runtime.remove_from_layout(id, x, y);
                    } else {
                        runtime.set_output_position(id, x, y);
                    }

                    // Read the resulting state back off the committed output.
                    // Owned copies only — the `name` string is cloned, nothing
                    // borrows the config or the output past this scope.
                    let name = Output::<'_>::from_raw(output).name();
                    applied.push(AppliedHead {
                        name,
                        enabled: (*output).enabled,
                        width: (*output).width,
                        height: (*output).height,
                        refresh_mhz: (*output).refresh,
                        x,
                        y,
                        scale: (*output).scale,
                        transform: Transform::try_from((*output).transform)
                            .unwrap_or(Transform::Normal),
                    });
                }
            }
        } else {
            // Pure test: check every head, changing nothing.
            for &head in &heads {
                if !run_head_state(head, false) {
                    all_ok = false;
                }
            }
        }

        // EXACTLY ONE reply, EXACTLY ONCE, then destroy the config on EVERY
        // path — the compositor owns it and must free it exactly once.
        if all_ok {
            sys::wlr_output_configuration_v1_send_succeeded(config.as_ptr());
        } else {
            sys::wlr_output_configuration_v1_send_failed(config.as_ptr());
        }
        sys::wlr_output_configuration_v1_destroy(config.as_ptr());

        // Notify only on a fully-successful apply. Owned payload staged next to
        // its marker so the deferred-delivery contract holds (see
        // `Session::applied_heads`).
        if apply && all_ok {
            (*session).applied_heads.borrow_mut().push_back(applied);
            let deliver = (*session).deliver;
            (*session)
                .dispatcher
                .emit(&*session, Event::OutputConfigurationApplied, deliver);
        }
    }
}

/// A locker took a lock on the session — the security core. wlroots hands this
/// a `wlr_session_lock_v1` the instant a client binds
/// `ext_session_lock_manager_v1` and sends `lock`. This **synchronously**
/// enters the locked state ([`Runtime::begin_session_lock`]: `session_locked =
/// true`, the lock recorded, keyboard focus pulled off whatever normal client
/// held it), links the lock's own `new_surface`/`unlock`/`destroy` listeners,
/// and then notifies the handler via `session_lock_changed(true)`. The state
/// change is applied here and now, not deferred behind the handler — the lock
/// is in force the moment this returns, whatever a handler does.
///
/// A new lock may arrive while [`Runtime::is_session_locked`] is already
/// `true` — the previous locker died without unlocking, leaving the session
/// locked (see [`on_session_lock_destroy`]) — in which case this simply takes
/// over: `session_lock` was cleared to `None` with that lock, so recording
/// the new one and re-clearing focus is exactly right.
unsafe extern "C" fn on_new_session_lock<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into
    // `wlr_session_lock_manager_v1.events.new_lock`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a live `*mut wlr_session_lock_v1`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let lock = data.cast::<sys::wlr_session_lock_v1>();
        let Some(lock) = NonNull::new(lock) else {
            return;
        };

        if !accept_session_lock(session, lock) {
            return;
        }
        follow_session_lock(session, lock);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SessionLockChanged(true), deliver);
        let_go_of_refused_input(session);
    }
}

/// Lock the session with `lock` if no other is live and the handler lets its
/// client, or refuse it. Returns whether it was taken.
///
/// # Safety
///
/// `session` must be this run's, and `lock` live. It is destroyed if it is
/// refused, which tells its client `finished`.
unsafe fn accept_session_lock<S: Handlers>(
    session: *const Session<'_, S>,
    lock: NonNull<sys::wlr_session_lock_v1>,
) -> bool {
    // SAFETY: the runtime outlives the session. The lock is live, and stays so
    // while the handler is asked: only its client ends it, by a request or by
    // going, and no handler can have the clients' requests read, or flush.
    unsafe {
        let runtime = (*session).runtime;
        let deliver = (*session).deliver;
        // Only one lives at a time, whatever the handler says.
        let accepted = runtime.session_lock_ptr().is_none()
            && crate::SessionLockRequest::of(runtime, lock).is_some_and(|request| {
                // Without an answer it is a no.
                (*session)
                    .dispatcher
                    .ask(
                        &*session,
                        |state| state.session_lock_requested(&request),
                        deliver,
                    )
                    .unwrap_or(false)
            });
        if !accepted {
            sys::wlr_session_lock_v1_destroy(lock.as_ptr());
            return false;
        }

        // Enter the locked state synchronously — the security bit is set here,
        // before anything else runs.
        //
        // Locking pulls keyboard focus off whatever normal client held it,
        // which drives `relay_keyboard_focus`'s leave-path and deactivates a
        // live IME — but the relay itself cannot emit: `Runtime` holds no
        // `Session`, so it has no dispatcher to reach. Snapshot the oracle
        // before, and notify after when the lock's focus pull actually
        // settled a deactivate (active → inactive), so the compositor still
        // gets its overlay-hide cue on this path. A focus change the
        // compositor drives itself through the public `focus_*` /
        // `clear_keyboard_focus` API stays silent — there is no delivery path
        // outside a run, and the caller already knows focus moved.
        let ime_was_active = runtime.input_method_active();
        if !take_session_lock(runtime, lock) {
            return false;
        }
        // Each time, as it may be another locker, which brought them along.
        for device in runtime.virtual_devices() {
            ask_about_virtual_input(session, device);
        }
        runtime.settle_seat_keyboard();
        let had_touch = runtime.cancel_all_touch();
        if let Some(seat) = runtime.seat_ptr() {
            // The pointer left its surface, and a constraint goes with it.
            update_pointer_constraint_activation(session, std::ptr::null_mut(), seat.as_ptr());
        }
        if had_touch {
            let deliver = (*session).deliver;
            (*session)
                .dispatcher
                .emit(&*session, Event::TouchCancelled, deliver);
        }
        if ime_was_active && !runtime.input_method_active() {
            let deliver = (*session).deliver;
            (*session)
                .dispatcher
                .emit(&*session, Event::InputMethodDeactivated, deliver);
        }
        true
    }
}

/// Lock the session with `lock`, or refuse it. Returns whether it was taken.
///
/// # Safety
///
/// `lock` must be live, and is destroyed if it is refused.
unsafe fn take_session_lock(runtime: &Runtime, lock: NonNull<sys::wlr_session_lock_v1>) -> bool {
    // SAFETY: the lock is live, and the runtime outlives its own table, which
    // holds the registrations.
    unsafe {
        // Reject a second, concurrent lock. wlroots fires `new_lock` for EVERY
        // lock request; refusing one while another is still live is the
        // compositor's job. If we accepted it, a malicious client could take a
        // second lock over the already-locked session, cover the outputs to
        // drive `locked`, then `unlock_and_destroy` to unlock the session with
        // no user authentication — a full lock-screen bypass. Per
        // ext-session-lock, reject by destroying the new lock (this sends
        // `finished` to that client) and leave the existing lock untouched.
        // `session_lock_ptr()` is `None` both when never locked and when a
        // previous locker DIED (its destroy cleared it), so the legitimate
        // takeover-after-crash path is preserved; only a second lock over a
        // still-live one is refused.
        if runtime.session_lock_ptr().is_some() {
            sys::wlr_session_lock_v1_destroy(lock.as_ptr());
            return false;
        }
        release_input_method_keys(runtime);
        let inner = Rc::as_ptr(&runtime.inner).cast::<()>();
        let watch = [
            Registration::link_bare(
                &raw mut (*lock.as_ptr()).events.unlock,
                on_watched_session_unlock,
                inner,
                std::ptr::null(),
            ),
            Registration::link_bare(
                &raw mut (*lock.as_ptr()).events.destroy,
                on_watched_session_lock_destroy,
                inner,
                std::ptr::null(),
            ),
        ];
        runtime.begin_session_lock(lock, watch);
        true
    }
}

/// Have `runtime` hear of the locks that are asked for when no run does.
///
/// # Safety
///
/// `manager` must be live.
pub(crate) unsafe fn watch_session_lock_manager(
    runtime: &Runtime,
    manager: NonNull<sys::wlr_session_lock_manager_v1>,
) {
    let inner = Rc::as_ptr(&runtime.inner).cast::<()>();
    // SAFETY: the manager is live, and the runtime outlives its own cell, which
    // holds the registrations until the manager goes.
    let watch = unsafe {
        [
            Registration::link_bare(
                &raw mut (*manager.as_ptr()).events.new_lock,
                on_watched_new_session_lock,
                inner,
                std::ptr::null(),
            ),
            Registration::link_bare(
                &raw mut (*manager.as_ptr()).events.destroy,
                on_watched_session_lock_manager_destroy,
                inner,
                std::ptr::null(),
            ),
        ]
    };
    *runtime.inner.session_lock_manager_watch.borrow_mut() = Some(watch);
}

/// The runtime's own listener on a waiting lock's `destroy`.
unsafe extern "C" fn on_waiting_session_lock_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_watched_new_session_lock`, and otherwise as for
    // `on_watched_session_lock_destroy`.
    unsafe {
        let inner = (*bound_of(l))
            .session
            .cast::<crate::runtime::RuntimeInner>();
        let mut waiting = (*inner).waiting_locks.borrow_mut();
        waiting.retain(|(_, watch)| watch.listener_addr() != l as usize);
    }
}

/// The runtime's own listener on `new_lock`, for the time that no run has one.
/// There is no handler to ask, so the lock waits for the next run: see
/// [`resume_session_lock`].
unsafe extern "C" fn on_watched_new_session_lock(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `watch_session_lock_manager`, whose `session` is the
    // runtime that holds the registration, and so is live. The signal carries a
    // live lock.
    unsafe {
        let runtime = Runtime::from_inner((*bound_of(l)).session.cast());
        let Some(lock) = NonNull::new(data.cast::<sys::wlr_session_lock_v1>()) else {
            return;
        };
        if runtime.inner.run_takes_locks.get() {
            return;
        }
        let watch = Registration::link_bare(
            &raw mut (*lock.as_ptr()).events.destroy,
            on_waiting_session_lock_destroy,
            Rc::as_ptr(&runtime.inner).cast(),
            std::ptr::null(),
        );
        runtime.inner.waiting_locks.borrow_mut().push((lock, watch));
    }
}

/// The lock manager goes with its display, and wlroots asserts that nobody
/// listens to it any more.
unsafe extern "C" fn on_watched_session_lock_manager_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_watched_new_session_lock`. Unlinking the firing
    // listener is sound: libwayland's walk has moved past it.
    unsafe {
        let inner = (*bound_of(l))
            .session
            .cast::<crate::runtime::RuntimeInner>();
        let watch = (*inner).session_lock_manager_watch.take();
        drop(watch);
    }
}

/// Link this run's listeners into `lock`, after the runtime's own, which so
/// have done their part when these are called.
///
/// # Safety
///
/// `session` must be this run's, and `lock` the runtime's active lock.
unsafe fn follow_session_lock<S: Handlers>(
    session: *const Session<'_, S>,
    lock: NonNull<sys::wlr_session_lock_v1>,
) {
    // SAFETY: the lock is live, and the session outlives its own table, which
    // holds the listeners.
    unsafe {
        // Link the lock's three signals. Null liveness flag: each is dropped
        // from inside `on_session_lock_destroy`, while the lock is still
        // alive, the same discipline the toplevel listeners use.
        let new_surface = Registration::link_bare(
            &raw mut (*lock.as_ptr()).events.new_surface,
            on_session_lock_new_surface::<S>,
            session.cast::<()>(),
            std::ptr::null(),
        );
        let unlock = Registration::link_bare(
            &raw mut (*lock.as_ptr()).events.unlock,
            on_session_unlock::<S>,
            session.cast::<()>(),
            std::ptr::null(),
        );
        let destroy = Registration::link_bare(
            &raw mut (*lock.as_ptr()).events.destroy,
            on_session_lock_destroy::<S>,
            session.cast::<()>(),
            std::ptr::null(),
        );
        // Key by the destroy listener's own address, not the lock pointer:
        // wlroots emits the lock's `destroy` with a null `data`, so the
        // destroy handler recovers the key from the `l` it is handed (equal to
        // this address), never from the object pointer.
        let key = destroy.listener_addr();
        (*session).session_locks.borrow_mut().insert(
            key,
            SessionLockListeners {
                _new_surface: new_surface,
                _unlock: unlock,
                _destroy: destroy,
            },
        );
    }
}

/// Catch up with what became of the session lock since the last run: take a lock
/// that was asked for if the handler lets its client, tell the handler of a
/// change, and go on with a lock that is held, and with its surfaces, including
/// those that came between the runs.
///
/// # Safety
///
/// `session` must be this run's.
unsafe fn resume_session_lock<S: Handlers>(session: *const Session<'_, S>) {
    // SAFETY: the runtime outlives the session. A lock that it names is live,
    // by its own watch, and so are the lock surfaces in its list, which nothing
    // here changes; the list is read before anything else is called.
    unsafe {
        let runtime = (*session).runtime;
        loop {
            // None is added any more. The first stays in its place as long as it
            // may go, so that its going is heard of.
            let first = runtime.inner.waiting_locks.borrow().first().map(|w| w.0);
            let Some(lock) = first else {
                break;
            };
            let taken = accept_session_lock(session, lock);
            if taken {
                let watch = runtime.inner.waiting_locks.borrow_mut().remove(0);
                drop(watch);
            }
        }
        let locked = runtime.is_session_locked();
        if runtime.inner.told_locked.get() != locked {
            let deliver = (*session).deliver;
            (*session)
                .dispatcher
                .emit(&*session, Event::SessionLockChanged(locked), deliver);
            if !locked {
                refresh_pointer_focus(session);
            }
        }
        if locked {
            let_go_of_refused_input(session);
        }
        let Some(lock) = runtime.session_lock_ptr() else {
            return;
        };
        follow_session_lock(session, lock);
        let mut surfaces = Vec::new();
        let head = &raw mut (*lock.as_ptr()).surfaces;
        // The newest is at the head.
        let mut link = (*head).prev;
        while link != head {
            surfaces.push(NonNull::new_unchecked(
                link.byte_sub(std::mem::offset_of!(sys::wlr_session_lock_surface_v1, link))
                    .cast::<sys::wlr_session_lock_surface_v1>(),
            ));
            link = (*link).prev;
        }
        for surface in surfaces {
            follow_lock_surface(session, surface);
        }
    }
}

/// The runtime's own listener on the active lock's `unlock`, for the time that no
/// run has one. A run's is [`on_session_unlock`], which asks the handler.
unsafe extern "C" fn on_watched_session_unlock(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `take_session_lock`, whose `session` is the runtime
    // that holds the registration, and so is live.
    unsafe {
        let runtime = Runtime::from_inner((*bound_of(l)).session.cast());
        if !runtime.inner.run_takes_locks.get() {
            end_session_lock(&runtime);
        }
    }
}

/// The locker unlocks, and may: the only thing that ends the locked state.
fn end_session_lock(runtime: &Runtime) {
    // The window that the pointer is on next did not see it begin.
    crate::runtime::GesturePhase::cancel_all(runtime);
    // One that a client took meanwhile would keep the focus from the window that
    // is to have it.
    runtime.end_explicit_grabs();
    runtime.unlock_session();
}

/// The runtime's own listener on the active lock's `destroy`, which hears it in
/// a run or not. The next locker is let in from here on, and not before.
unsafe extern "C" fn on_watched_session_lock_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_watched_session_unlock`. Unlinking the firing listener
    // is sound: libwayland's walk has moved past it.
    unsafe {
        let inner = (*bound_of(l))
            .session
            .cast::<crate::runtime::RuntimeInner>();
        (*inner).forget_session_lock();
    }
}

/// The runtime's own listener on a lock surface's `destroy`, which hears it in
/// a run or not.
unsafe extern "C" fn on_watched_lock_surface_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `follow_lock_surface`, and otherwise as for
    // `on_watched_session_lock_destroy`.
    unsafe {
        let inner = (*bound_of(l))
            .session
            .cast::<crate::runtime::RuntimeInner>();
        (*inner).forget_lock_surface(l as usize);
        let runtime = Runtime::from_inner(inner);
        runtime.refresh_idle_inhibited();
        runtime.focus_a_lock_surface();
    }
}

/// Have `runtime` keep the lock surfaces where the outputs are in `layout`.
///
/// # Safety
///
/// `layout` must be live.
pub(crate) unsafe fn watch_output_layout(
    runtime: &Runtime,
    layout: NonNull<sys::wlr_output_layout>,
) {
    let inner = Rc::as_ptr(&runtime.inner).cast::<()>();
    // SAFETY: the layout is live, and the runtime outlives its own cell, which
    // holds the registrations until the layout goes.
    let watch = unsafe {
        [
            Registration::link_bare(
                &raw mut (*layout.as_ptr()).events.change,
                on_watched_output_layout_change,
                inner,
                std::ptr::null(),
            ),
            Registration::link_bare(
                &raw mut (*layout.as_ptr()).events.destroy,
                on_watched_output_layout_destroy,
                inner,
                std::ptr::null(),
            ),
        ]
    };
    *runtime.inner.output_layout_watch.borrow_mut() = Some(watch);
}

/// The runtime's own listener on the output layout's `change`, which hears it in
/// a run or not.
unsafe extern "C" fn on_watched_output_layout_change(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `watch_output_layout`, whose `session` is the runtime
    // that holds the registration, and so is live.
    unsafe {
        Runtime::from_inner((*bound_of(l)).session.cast()).arrange_lock_surfaces();
    }
}

/// The output layout goes with its display, and wlroots asserts that nobody
/// listens to it any more.
unsafe extern "C" fn on_watched_output_layout_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_watched_output_layout_change`. Unlinking the firing
    // listener is sound: libwayland's walk has moved past it.
    unsafe {
        let inner = (*bound_of(l))
            .session
            .cast::<crate::runtime::RuntimeInner>();
        let watch = (*inner).output_layout_watch.take();
        drop(watch);
    }
}

/// Have `runtime` know `output` for as long as it lives.
///
/// # Safety
///
/// `output` must be live.
pub(crate) unsafe fn watch_output(runtime: &Runtime, output: NonNull<sys::wlr_output>) {
    // SAFETY: the output is live, and the runtime outlives its own table, which
    // holds the registration.
    unsafe {
        let inner = Rc::as_ptr(&runtime.inner).cast::<()>();
        let watch = [
            Registration::link_bare(
                &raw mut (*output.as_ptr()).events.destroy,
                on_known_output_destroy,
                inner,
                std::ptr::null(),
            ),
            Registration::link_bare(
                &raw mut (*output.as_ptr()).events.commit,
                on_known_output_commit,
                inner,
                std::ptr::null(),
            ),
            Registration::link_bare(
                &raw mut (*output.as_ptr()).events.present,
                on_known_output_present,
                inner,
                std::ptr::null(),
            ),
        ];
        runtime.record_known_output(output, watch);
    }
}

/// The runtime's own listener on an output's `destroy`, which hears it in a run
/// or not.
unsafe extern "C" fn on_known_output_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `watch_output`, and otherwise as for
    // `on_watched_session_lock_destroy`.
    unsafe {
        let runtime = Runtime::from_inner((*bound_of(l)).session.cast());
        runtime.inner.forget_known_output(l as usize);
        // It may have been the last one that a locker waited for.
        runtime.send_locked_if_presented();
    }
}

/// The runtime's own listener on an output's `commit`, which hears it in a run
/// or not: a locker waits for a frame that shows the session locked.
unsafe extern "C" fn on_known_output_commit(l: *mut sys::wl_listener, data: *mut std::ffi::c_void) {
    // SAFETY: linked by `watch_output`, whose `session` is the runtime that
    // holds the registration, and so is live. The signal carries a live
    // `*mut wlr_output_event_commit`, with its output and state set.
    unsafe {
        let runtime = Runtime::from_inner((*bound_of(l)).session.cast());
        let event = data.cast::<sys::wlr_output_event_commit>();
        let buffer = sys::wlr_output_state_field::WLR_OUTPUT_STATE_BUFFER.0;
        let new_frame = (*(*event).state).committed & buffer != 0;
        let enabled = sys::wlr_output_state_field::WLR_OUTPUT_STATE_ENABLED.0;
        if (*(*event).state).committed & enabled != 0 && !(*(*event).state).enabled {
            // The next input is to wake it.
            runtime.inner.locked_activity_told.set(None);
        }
        if let Some(output) = NonNull::new((*event).output) {
            runtime.output_committed(output, new_frame);
        }
    }
}

/// The runtime's own listener on an output's `present`, which hears it in a run
/// or not.
unsafe extern "C" fn on_known_output_present(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_known_output_commit`. The signal carries a live
    // `*mut wlr_output_event_present`, with its output set.
    unsafe {
        let runtime = Runtime::from_inner((*bound_of(l)).session.cast());
        let event = data.cast::<sys::wlr_output_event_present>();
        if let Some(output) = NonNull::new((*event).output) {
            runtime.output_presented(output, (*event).commit_seq, (*event).presented);
        }
    }
}

/// A lock surface arrived for the active lock — one per output the locker
/// wants to cover. See [`follow_lock_surface`].
unsafe extern "C" fn on_session_lock_new_surface<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener linked into a live
    // `wlr_session_lock_v1.events.new_surface`, whose `session` is the paired
    // `*const Session<'_, S>`. The signal carries a live
    // `*mut wlr_session_lock_surface_v1`, with its `.output` and `.surface`
    // set.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let lock_surface = data.cast::<sys::wlr_session_lock_surface_v1>();
        if let Some(lock_surface) = NonNull::new(lock_surface) {
            follow_lock_surface(session, lock_surface);
        }
    }
}

/// Shows a lock surface on its output, in [`Band::Lock`], unless an earlier run
/// has done that, and links this run's commit/destroy listeners. The commit
/// listener has the pointer enter what is under it.
///
/// # Safety
///
/// `session` must be this run's, and `lock_surface` a live one of the active
/// lock that this run does not follow yet.
unsafe fn follow_lock_surface<S: Handlers>(
    session: *const Session<'_, S>,
    lock_surface: NonNull<sys::wlr_session_lock_surface_v1>,
) {
    // SAFETY: the lock surface is live, with its `.output` and `.surface` set.
    // The session outlives its own table, and the runtime its own, which hold
    // the listeners.
    unsafe {
        let runtime = (*session).runtime;
        let (Some(output), Some(surface)) = (
            NonNull::new((*lock_surface.as_ptr()).output),
            NonNull::new((*lock_surface.as_ptr()).surface),
        ) else {
            return;
        };

        let surfaces = runtime.inner.lock_surfaces.borrow();
        let known = surfaces.iter().any(|entry| entry.raw == lock_surface);
        drop(surfaces);
        if !known {
            // No lock band means graphics was never initialised — drop the surface
            // rather than dereference a null tree, the same shape `on_new_toplevel`
            // takes for its band.
            let Some(lock_band) = runtime.band_ptr(Band::Lock) else {
                return;
            };

            // Render the lock surface in the topmost lock band.
            let tree = sys::wlr_scene_subsurface_tree_create(lock_band.as_ptr(), surface.as_ptr());
            let Some(tree) = NonNull::new(tree) else {
                return;
            };
            let watch = Registration::link_bare(
                &raw mut (*lock_surface.as_ptr()).events.destroy,
                on_watched_lock_surface_destroy,
                Rc::as_ptr(&runtime.inner).cast::<()>(),
                std::ptr::null(),
            );
            runtime.record_lock_surface(crate::runtime::LockSurfaceEntry {
                raw: lock_surface,
                output,
                surface,
                tree,
                asked: Cell::new(None),
                at: Cell::new(None),
                watch,
            });
        }
        let surface = surface.as_ptr();

        // Destroy unlinks both. Both
        // null-liveness, both dropped from `on_session_lock_surface_destroy`.
        let commit = Registration::link_bare(
            &raw mut (*surface).events.commit,
            on_session_lock_surface_commit::<S>,
            session.cast::<()>(),
            std::ptr::null(),
        );
        let destroy = Registration::link_bare(
            &raw mut (*lock_surface.as_ptr()).events.destroy,
            on_session_lock_surface_destroy::<S>,
            session.cast::<()>(),
            std::ptr::null(),
        );
        // Key by the destroy listener's own address, not the lock surface
        // pointer: wlroots emits this surface's `destroy` with a null `data`,
        // so the destroy handler recovers the key from the `l` it is handed
        // (equal to this address), never from the object pointer.
        let key = destroy.listener_addr();
        (*session).lock_surfaces.borrow_mut().insert(
            key,
            LockSurfaceListeners {
                _commit: commit,
                _destroy: destroy,
            },
        );

        // The generic surface view, alongside this lock surface's own
        // commit/destroy listeners. Installed last so the early returns above
        // (no lock band, no tree) leave a surface wlroots is about to free
        // untracked rather than recorded and then stranded.
        let _ = install_surface_listeners(session, surface);
    }
}

/// A lock surface committed, and may have been mapped with that. `data` (the
/// surface) is unused.
unsafe extern "C" fn on_session_lock_surface_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_session_lock_new_surface` into a live lock
    // surface's underlying `wlr_surface.events.commit`, unlinked before that
    // surface is freed.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        // The pointer lost its focus to the lock, and may well rest here.
        let unfocused = runtime
            .seat_ptr()
            .is_some_and(|seat| (*seat.as_ptr()).pointer_state.focused_surface.is_null());
        if unfocused {
            refresh_pointer_focus(session);
        }
    }
}

/// A lock surface is about to be freed. Unlinks this run's own commit/destroy
/// listeners by removing its `lock_surfaces` entry. The runtime's own watch has
/// dropped its scene tree already: see [`on_watched_lock_surface_destroy`].
unsafe extern "C" fn on_session_lock_surface_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `follow_lock_surface` into this lock surface's own
    // `events.destroy`; the lock surface is still live memory for this
    // emission. wlroots emits this signal with a **null** `data`
    // (`wlr_session_lock_v1.c`'s `lock_surface_destroy` passes NULL, then
    // asserts the listener list is empty), so identity comes from `l`, under
    // whose address the entry was keyed.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let removed = (*session).lock_surfaces.borrow_mut().remove(&(l as usize));
        drop(removed);
    }
}

/// The active locker asked to **unlock** the session. If the handler lets it,
/// this does so, and notifies the handler via `session_lock_changed(false)`. The
/// compositor re-establishes its own focus from that callback.
///
/// If not, there is nothing to be done here: its lock is destroyed right after
/// this, by its own request, and [`on_session_lock_destroy`] finds the session
/// still locked, as with a locker that died.
unsafe extern "C" fn on_session_unlock<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `follow_session_lock` into a live
    // `wlr_session_lock_v1.events.unlock`, whose `session` is the paired
    // `*const Session<'_, S>`. `_data` unused — the active lock is already
    // recorded on the runtime.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let may = (*session).dispatcher.ask(
            &*session,
            |state| state.session_unlock_requested(),
            (*session).deliver,
        );
        // Without an answer it is a no.
        if !may.unwrap_or(false) {
            return;
        }
        end_session_lock(runtime);

        // Its modifiers were zeroed for the lock, and its keyboard may have
        // changed since.
        if let (Some(grab), Some(kb)) = (input_method_grab(runtime), runtime.typed_on()) {
            set_grab_keyboard(runtime, grab, kb);
            let mut modifiers = runtime.modifiers_of(kb).to_raw();
            let modifiers = &raw mut modifiers;
            sys::wlr_input_method_keyboard_grab_v2_send_modifiers(grab.as_ptr(), modifiers);
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SessionLockChanged(false), deliver);
    }
}

/// The active `wlr_session_lock_v1` is about to be freed — **the security
/// invariant lives here**. wlroots frees the lock either after an `unlock`
/// (the client's own teardown) or when the locker dies. These two must be told
/// apart:
///
/// - **After a genuine unlock** ([`end_session_lock`] ran first): the
///   session is already unlocked; this just finishes the teardown.
///
/// - **Without an unlock** (the locker crashed or was killed, or the handler
///   did not let it): the session
///   **stays locked**. `session_locked` is left `true`, the lock band stays in place
///   (now blank — the dead client's surface trees are dropped, but input is
///   still refused to every normal client by the focus/hit-test gates), and
///   `session_lock_changed(false)` is **never** fired. A subsequent
///   lock may take over, by [`take_session_lock`], and eventually unlock. This
///   is what keeps the screen locked when a lock screen crashes; it is reviewed
///   adversarially and must not be weakened.
///
/// The runtime's own watch has forgotten the lock already, and never touches
/// `session_locked`: see [`on_watched_session_lock_destroy`].
unsafe extern "C" fn on_session_lock_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `follow_session_lock` into this lock's own
    // `events.destroy`; the lock is still live memory for this emission.
    // wlroots emits this signal with a **null** `data`, so identity comes from
    // `l` — the address of this handler's own listener, under which
    // `follow_session_lock` keyed the `session_locks` entry — not from the
    // object pointer.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;

        // Unlink this lock's own three listeners.
        let key = l as usize;
        let removed = (*session).session_locks.borrow_mut().remove(&key);
        drop(removed);

        if !runtime.is_session_locked() {
            // Genuine unlock already ran: teardown is complete, session is
            // unlocked, handler was already told. Only now are the lock
            // surfaces out of the pointer's way.
            refresh_pointer_focus(session);
        } else {
            // SECURITY: the locker died without unlocking. Keep the session
            // locked — do NOT clear `session_locked`, do NOT fire
            // `session_lock_changed(false)`. The dead client's surfaces are
            // gone (their trees dropped above), so pull keyboard focus off
            // them; input stays refused to normal clients by the gates.
            //
            // The focus pull drives `relay_keyboard_focus`'s leave-path and
            // deactivates a live IME — but the relay itself cannot emit
            // (`Runtime` holds no `Session`, so no dispatcher to reach), so
            // the oracle is snapshotted before and the deactivate notified
            // after, exactly as `on_new_session_lock` does.
            let ime_was_active = runtime.input_method_active();
            runtime.end_explicit_grabs();
            runtime.clear_keyboard_focus();
            if ime_was_active && !runtime.input_method_active() {
                let deliver = (*session).deliver;
                (*session)
                    .dispatcher
                    .emit(&*session, Event::InputMethodDeactivated, deliver);
            }
        }
    }
}

unsafe extern "C" fn on_new_toplevel<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener
    // `register_toplevel_shell` linked into `wlr_xdg_shell.events.new_toplevel`,
    // whose `session` is the `*const Session<'_, S>` paired with this
    // instantiation. The signal carries a `*mut wlr_xdg_toplevel`, live and
    // fully initialised — its `base` and `base->surface` included — at the
    // point wlroots announces it.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let toplevel = data.cast::<sys::wlr_xdg_toplevel>();
        let base = (*toplevel).base;
        if base.is_null() {
            return;
        }
        let surface = (*base).surface;
        if surface.is_null() {
            return;
        }

        // The id lives on the surface's addon set, which is the only one that
        // exists here and the one that dies with the toplevel.
        let id = ToplevelId(ensure_id_raw(&raw mut (*surface).addons));

        // No scene to insert into if `init_graphics` was never called —
        // possible if a consumer creates the shell without it, and not this
        // callback's mistake to recover from. Drop the announcement rather
        // than dereference a null tree.
        let Some(toplevel_band) = (*session).runtime.toplevel_band_ptr() else {
            return;
        };

        // Insert into the scene before the handler runs, so that a handler
        // positioning the window by id finds a node to position. Parented
        // into the toplevel band, not the scene root directly — see
        // `Layer`'s own doc for why this is what makes `raise_toplevel`
        // (and every layer surface's fixed position relative to it)
        // structurally correct rather than an ordering that the next
        // toplevel or the next raise call can undo.
        let tree = sys::wlr_scene_xdg_surface_create(toplevel_band.as_ptr(), base);
        let Some(tree) = NonNull::new(tree) else {
            return;
        };
        let Some(raw) = NonNull::new(toplevel) else {
            return;
        };

        // Five listeners, all with a null liveness flag: each is dropped from
        // inside the destroy emission, while the object is still alive, which
        // is a stronger guarantee than any flag (see `Registration::drop`).
        //
        // Every one of them carries `id` in its own `BoundKind::Toplevel` rather
        // than recovering it from `data` at callback time: wlroots emits
        // `wlr_surface.events.map`/`.unmap` and
        // `wlr_xdg_toplevel.events.set_title`/`.destroy` with a **null**
        // `data` argument (confirmed against the 0.20 C sources), so a
        // callback that read the id out of `data` would dereference a null
        // pointer on the first real client. Only `commit` (which does carry
        // the surface) and `on_new_toplevel` itself (which carries the
        // toplevel) get to use `data` for identity; the other four use the
        // `Bound` instead. See `BoundKind::Toplevel`'s own doc for the fuller
        // argument.
        let commit = Registration::link_toplevel(
            &raw mut (*surface).events.commit,
            on_surface_commit::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let map = Registration::link_toplevel(
            &raw mut (*surface).events.map,
            on_toplevel_map::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let unmap = Registration::link_toplevel(
            &raw mut (*surface).events.unmap,
            on_toplevel_unmap::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let set_title = Registration::link_toplevel(
            &raw mut (*toplevel).events.set_title,
            on_toplevel_set_title::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let destroy = Registration::link_toplevel(
            &raw mut (*toplevel).events.destroy,
            on_toplevel_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let request_maximize = Registration::link_toplevel(
            &raw mut (*toplevel).events.request_maximize,
            on_toplevel_request_maximize::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let request_fullscreen = Registration::link_toplevel(
            &raw mut (*toplevel).events.request_fullscreen,
            on_toplevel_request_fullscreen::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let request_minimize = Registration::link_toplevel(
            &raw mut (*toplevel).events.request_minimize,
            on_toplevel_request_minimize::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let request_move = Registration::link_toplevel(
            &raw mut (*toplevel).events.request_move,
            on_toplevel_request_move::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let request_resize = Registration::link_toplevel(
            &raw mut (*toplevel).events.request_resize,
            on_toplevel_request_resize::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        // The same shape as `request_resize`, on the
        // toplevel's own `events.request_show_window_menu`.
        let request_show_window_menu = Registration::link_toplevel(
            &raw mut (*toplevel).events.request_show_window_menu,
            on_toplevel_request_show_window_menu::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        // Popups created on this toplevel. Linked on the
        // toplevel's `base` rather than on `wlr_xdg_shell` so the parent is
        // knowable — see `on_new_popup`'s own doc.
        let new_popup = Registration::link_toplevel(
            &raw mut (*base).events.new_popup,
            on_new_popup::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );

        // The registrations own the callbacks' backing memory, so they live in
        // the session's table alongside the entry, and are dropped when it is
        // removed. Each `Bound` carries the toplevel in
        // `BoundKind::Toplevel`; the commit callback recovers it from the
        // surface's addon set instead, where `ensure_id_raw` put it, since
        // its signal hands it the surface directly.
        let displaced = (*session).toplevels.borrow_mut().insert(
            id,
            ToplevelListeners {
                _commit: commit,
                _map: map,
                _unmap: unmap,
                _set_title: set_title,
                _destroy: destroy,
                _request_maximize: request_maximize,
                _request_fullscreen: request_fullscreen,
                _request_minimize: request_minimize,
                _request_move: request_move,
                _request_resize: request_resize,
                _request_show_window_menu: request_show_window_menu,
                _new_popup: new_popup,
            },
        );
        drop(displaced);

        (*session).runtime.record_toplevel(id, raw, tree);

        // The generic surface view, alongside the role view just recorded. The
        // returned id is not needed here — the role listener above already
        // carries the toplevel id — so it is dropped explicitly.
        let _ = install_surface_listeners(session, surface);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::NewToplevel(id), deliver);
        // An object of the KDE protocol that was made before the toplevel.
        if let Some(mode) = (*session).runtime.server_decoration_mode(id) {
            (*session).dispatcher.emit(
                &*session,
                Event::ServerDecorationChanged(id, Some(mode)),
                deliver,
            );
        }
    }
}

/// The decision `toplevel_id_of_surface` makes, separated from the FFI so it can
/// be tested without a live `wlr_surface`.
///
/// An id addon on a popup's surface is a real id — it is just not a
/// **toplevel's**. Returning `None` is the honest answer; returning the id
/// anyway would be a `ToplevelId` naming a popup, and the only thing standing
/// between that and a wrong-window bug would be the table miss that happens to
/// follow at every current call site.
fn toplevel_id_if_not_a_popup(id: Option<ToplevelId>, is_popup: bool) -> Option<ToplevelId> {
    if is_popup { None } else { id }
}

/// Recover the [`ToplevelId`] a surface's id addon carries, if any — and if the
/// surface is not in fact a popup's.
///
/// The role check is not cosmetic. Since 0.20.28 a popup's `wlr_surface`
/// carries an id addon of its own (that is where `PopupId` lives, for the same
/// reason `ToplevelId` does), and `find_id` cannot tell the two apart: they come
/// from one process-wide counter, so they never collide, but without this check
/// they are freely mislabelled.
///
/// # Safety
///
/// `surface` must be a live `wlr_surface` with an initialised addon set.
unsafe fn toplevel_id_of_surface(surface: *mut sys::wlr_surface) -> Option<ToplevelId> {
    // SAFETY: the caller guarantees the surface is live.
    unsafe {
        let id = find_id(&raw const (*surface).addons).map(ToplevelId);
        let is_popup = !sys::wlr_xdg_popup_try_from_wlr_surface(surface).is_null();
        toplevel_id_if_not_a_popup(id, is_popup)
    }
}

/// Which parent a `new_popup` listener's `Bound` names.
///
/// `on_new_popup` is linked into three different signals — a toplevel's base, a
/// layer surface's own, and a popup's base — and each site fills exactly one id
/// slot. The kind is the *only* source of this answer: the signal's `data` is
/// the new popup, and `(*popup).parent` is NULL for a layer-shell popup, which
/// is precisely the case that has to be distinguished.
///
/// `None` when the kind names no parent, which cannot happen from the three
/// sites above. The announcement is dropped in that case rather than guessed
/// at: attaching a popup to the wrong window is worse than not attaching it,
/// and `unreachable!()` is not available on a path reached from an
/// `extern "C"` frame, where a panic aborts the process.
fn popup_parent_from_slots(kind: &BoundKind) -> Option<PopupParent> {
    match *kind {
        BoundKind::Toplevel(t) => Some(PopupParent::Toplevel(t)),
        BoundKind::Layer(l) => Some(PopupParent::Layer(l)),
        BoundKind::Popup(p) => Some(PopupParent::Popup(p)),
        _ => None,
    }
}

unsafe extern "C" fn on_surface_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into this surface's `events.commit`
    // and unlinked (from `on_toplevel_destroy`) before the surface is freed;
    // `data` is the `wlr_surface`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let surface = data.cast::<sys::wlr_surface>();
        let Some(id) = toplevel_id_of_surface(surface) else {
            return;
        };
        let Some(entry) = (*session).runtime.toplevel_entry(id) else {
            return;
        };
        let base = (*entry.raw.as_ptr()).base;
        if base.is_null() || !(*base).initial_commit {
            return;
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::ToplevelInitialCommit(id), deliver);

        // The decoration default-answer synthesis below reads
        // `take_staged_decoration_mode`/`decoration_answered` *after* the
        // `ToplevelInitialCommit` emit above and assumes that emit delivered
        // synchronously — that the handler has already run, so this state
        // reflects whatever it negotiated. That holds on the only path any
        // public API reaches: a first commit driven from the event loop with
        // no handler on the stack, where `emit` runs `deliver` inline.
        //
        // It does *not* hold if this callback ever fires re-entrantly from
        // inside a running handler (a nested synchronous commit).
        // `Dispatcher::emit` would then see `in_dispatch` already set, queue
        // `ToplevelInitialCommit` for `deliver_all` to run *after* the outer
        // handler returns, and come back here before the handler has run —
        // so synthesizing now would answer from pre-handler state and could
        // re-send a `ServerSide` default over the answer the deferred handler
        // is about to negotiate (the 0.20.8 bug class). Gating on
        // `in_handler()` keeps the synthesis on the synchronous path only; in
        // the deferred case it is skipped and the queued
        // `ToplevelInitialCommit` still reaches the handler through
        // `deliver_all`. No public API produces that nested commit today, so
        // this is latent — the gate is what stops it becoming live.
        if !crate::dispatch::in_handler() {
            // If this toplevel has a decoration, this is the first point at
            // which answering it is safe: `wlr_xdg_surface_schedule_configure`
            // — which both `Runtime::set_decoration_mode` and the client's own
            // `set_mode` request funnel into — asserts `surface->initialized`,
            // and `initial_commit` handling (above `base.initial_commit`'s
            // gate at the top of this function) is exactly what just made that
            // true. See `Runtime::set_decoration_mode`'s own doc for the full
            // argument. Two cases follow from whether a `request_mode` already
            // ran for this decoration before this commit:
            if let Some(mode) = (*session).runtime.take_staged_decoration_mode(id) {
                // It did: the client called `set_mode`/`unset_mode` before
                // committing, `on_decoration_request_mode` already gave the
                // handler its say, and the resulting decision — the handler's,
                // or the dispatch-layer default — was staged rather than sent
                // because the surface was not yet initialized then. Flush it
                // now; `set_decoration_mode` takes the immediate path this
                // time, since `initialized` just went true.
                (*session).runtime.set_decoration_mode(id, mode);
            } else if !(*session).runtime.decoration_answered(id) {
                // It did not, *and* nothing else has answered this decoration
                // either. The guard is `decoration_answered`, not "nothing is
                // staged": the `ToplevelInitialCommit` emitted just above runs
                // with `initialized` already true, so a handler that answers
                // from `initial_commit` sends immediately and leaves `staged`
                // empty — indistinguishable, to a staged-only check, from a
                // decoration nobody has touched. 0.20.8 made exactly that
                // mistake and overrode such an answer with the server-side
                // default one statement later. `answered` latches on both of
                // `set_decoration_mode`'s branches, so it separates the two.
                if let Some(preference) = (*session).runtime.decoration_requested_preference(id) {
                    // A decoration exists (`decoration_requested_preference`
                    // returns `None` for a toplevel without one) but the client
                    // never called `set_mode` — legal, and what a client that
                    // wants the compositor to just decide does. Nothing has
                    // consulted the handler for it yet, so do that now, through
                    // the same event a real `request_mode` would produce.
                    // `deliver_all`'s arm answers it, and — since `initialized`
                    // is already true here — that answer is sent immediately
                    // rather than staged again.
                    (*session).dispatcher.emit(
                        &*session,
                        Event::RequestDecorationMode(id, preference),
                        deliver,
                    );
                }
            }
        }

        // xdg-shell requires an answer to the first commit. The handler may
        // already have staged one through `Runtime::set_toplevel_*`, in which
        // case wlroots coalesces this into that same configure; if it staged
        // nothing, this is what stops the client waiting forever. This also
        // picks up whichever decoration configure the block above just sent,
        // coalesced into the same wire message.
        sys::wlr_xdg_surface_schedule_configure(base);
    }
}

unsafe extern "C" fn on_toplevel_map<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into this surface's `events.map`.
    // `_data` is deliberately unused: wlroots 0.20 emits `wlr_surface.events.
    // map` with a **null** `data` argument (`wlr_compositor.c`), so the id
    // must come from `BoundKind::Toplevel`, which `on_new_toplevel` set at link
    // time — see that variant's own doc for the full argument.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        // Cannot be `None`: `on_new_toplevel` is the only site that installs
        // this callback and it always supplies a toplevel id. Handled rather
        // than unwrapped because this is an `extern "C"` frame, where a
        // panic aborts.
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::ToplevelMapped(id), deliver);
    }
}

unsafe extern "C" fn on_toplevel_unmap<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_toplevel_map` — `wlr_surface.events.unmap` is the
    // other signal `wlr_compositor.c` emits with a null `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::ToplevelUnmapped(id), deliver);
    }
}

unsafe extern "C" fn on_toplevel_set_title<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into `wlr_xdg_toplevel.events.
    // set_title`. `_data` is deliberately unused: wlroots 0.20 emits this
    // signal with a **null** `data` argument (`wlr_xdg_toplevel.c`), so the
    // id must come from `BoundKind::Toplevel` rather than from `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::ToplevelTitleChanged(id), deliver);
    }
}

/// A toplevel is about to be freed. Forget it *now*, whatever the handler does.
unsafe extern "C" fn on_toplevel_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into `wlr_xdg_toplevel.events.
    // destroy`; the toplevel is still alive for the duration of the
    // emission. `_data` is deliberately unused: wlroots 0.20 emits this
    // signal with a **null** `data` argument too (`wlr_xdg_toplevel.c`), so
    // — as for `on_toplevel_set_title` — the id comes from `BoundKind::Toplevel`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };

        // Both tables are cleared before the event is emitted, and that
        // ordering is the whole soundness argument for deferral: a destroy
        // queued behind a running handler is delivered long after wlroots
        // freed the object, so a lookup at delivery time would resolve the id
        // to freed memory. Clearing here means it simply misses.
        //
        // Removing the entry drops every registration it holds, one of which owns
        // this very `Bound`. `wl_signal_emit_mutable` advances past the
        // firing listener before calling us, so that is what it exists to
        // tolerate; `bound` is dangling from here on and is not touched again.
        (*session).runtime.forget_toplevel(id);
        let listeners = (*session).toplevels.borrow_mut().remove(&id);
        drop(listeners);
        // The toplevel dying first is one of the two orders a decoration and
        // its toplevel can die in; see `RuntimeInner::decorations`'s own
        // doc. `forget_toplevel` just purged the data-side table above —
        // this purges this run's listener registrations for the same id, if
        // any. wlroots *does* eventually free the decoration in this order
        // too — it posts the `orphaned` protocol error and destroys the
        // resource — but not from inside this emission: that happens from
        // wlroots' own `toplevel_destroy` listener on the decoration, which
        // was registered after this crate's (`get_toplevel_decoration` runs
        // after `on_new_toplevel`, and `wl_signal_add` appends), so it
        // fires *after* this callback returns. The decoration is therefore
        // still alive right now, so dropping — and so unlinking — these
        // registrations here is not a use-after-free; it is what makes
        // wlroots' later `assert`-on-empty-listener-lists (see
        // `on_toplevel_decoration_destroy`'s own doc) hold once that
        // listener does run.
        let decoration_listeners = (*session).decorations.borrow_mut().remove(&id);
        drop(decoration_listeners);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::ToplevelDestroyed(id), deliver);
    }
}

/// Mint (or recover) `surface`'s generic [`SurfaceId`], link the five generic
/// listeners that report on it, and record it in both the run's listener table
/// and the runtime's by-id table.
///
/// Called from every announce site that hands this crate a `wlr_surface` it
/// tracks — `on_new_toplevel`, `on_new_layer_surface`, `on_new_popup`,
/// `on_xwayland_surface_associate` and `on_session_lock_new_surface` — and
/// recursively from `on_new_subsurface` for a child. Idempotent per surface
/// per run: a surface whose id already has a row here is left alone, so a
/// second announcement of the same surface (an X11 window re-associating, say)
/// does not link a duplicate set.
///
/// The returned bool is **whether this call linked the listeners**, as opposed
/// to finding them already installed. `on_new_subsurface` uses it to emit
/// `SubsurfaceCreated` only for a child that was not already tracked, so a
/// repeated announcement cannot produce a duplicate event.
///
/// `None` only when `surface` is null, which no caller passes; handled rather
/// than asserted because every caller is an `extern "C"` frame where a panic
/// aborts the process.
///
/// # Safety
///
/// `session` must be the `*const Session<'_, S>` for this run, valid for as
/// long as the linked registrations live, and `surface` must be a live
/// `wlr_surface` with an initialised addon set.
unsafe fn install_surface_listeners<S: Handlers>(
    session: *const Session<'_, S>,
    surface: *mut sys::wlr_surface,
) -> Option<(SurfaceId, bool)> {
    // SAFETY: the caller guarantees `surface` is live and fully initialised,
    // its addon set included.
    unsafe {
        let raw = NonNull::new(surface)?;

        // Recover or attach the generic id. A present `find_surface_id` whose
        // id already has a session row means this surface was installed
        // earlier this run, so there is nothing to link.
        let id = match find_surface_id(&raw const (*raw.as_ptr()).addons) {
            Some(existing) => SurfaceId(existing),
            None => SurfaceId(ensure_surface_id_raw(&raw mut (*raw.as_ptr()).addons)),
        };
        if (*session).surfaces.borrow().contains_key(&id) {
            return Some((id, false));
        }

        // Five listeners, all with a null liveness flag: each is dropped from
        // inside the surface's own destroy emission, while it is still alive,
        // which is a stronger guarantee than any flag (see
        // `Registration::drop`). Every one carries `id` in `BoundKind::Surface`:
        // wlroots emits `wlr_surface.events.map`/`.unmap`/`.destroy` with a
        // **null** `data`, so none of those callbacks may read the id from the
        // signal.
        let surf = raw.as_ptr();
        let commit = Registration::link_surface(
            &raw mut (*surf).events.commit,
            on_surface_commit_generic::<S>,
            session.cast::<()>(),
            id,
        );
        let map = Registration::link_surface(
            &raw mut (*surf).events.map,
            on_surface_map_generic::<S>,
            session.cast::<()>(),
            id,
        );
        let unmap = Registration::link_surface(
            &raw mut (*surf).events.unmap,
            on_surface_unmap_generic::<S>,
            session.cast::<()>(),
            id,
        );
        let destroy = Registration::link_surface(
            &raw mut (*surf).events.destroy,
            on_surface_destroy_generic::<S>,
            session.cast::<()>(),
            id,
        );
        let new_subsurface = Registration::link_surface(
            &raw mut (*surf).events.new_subsurface,
            on_new_subsurface::<S>,
            session.cast::<()>(),
            id,
        );

        let displaced = (*session).surfaces.borrow_mut().insert(
            id,
            SurfaceListeners {
                _commit: commit,
                _map: map,
                _unmap: unmap,
                _destroy: destroy,
                _new_subsurface: new_subsurface,
            },
        );
        drop(displaced);

        (*session).runtime.record_surface(id, raw);
        // An idle inhibitor of it may be older than its role.
        (*session).runtime.refresh_idle_inhibited_by(raw);
        Some((id, true))
    }
}

/// A tracked surface committed.
unsafe extern "C" fn on_surface_commit_generic<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `install_surface_listeners` into this surface's
    // `events.commit`, unlinked before the surface is freed. `_data` is
    // deliberately unused: identity comes from `BoundKind::Surface`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Surface(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SurfaceCommitted(id), deliver);
    }
}

/// A tracked surface has a buffer and should be displayed.
unsafe extern "C" fn on_surface_map_generic<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_surface_commit_generic` — `wlr_surface.events.map` is
    // one of the signals wlroots emits with a null `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Surface(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SurfaceMapped(id), deliver);
    }
}

/// A tracked surface should no longer be displayed.
unsafe extern "C" fn on_surface_unmap_generic<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_surface_commit_generic` — `wlr_surface.events.unmap`
    // is the other null-`data` signal.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Surface(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SurfaceUnmapped(id), deliver);
    }
}

/// Forget `id`'s generic surface view and tell the handler it is gone.
///
/// Drops the runtime row and removes the session's listener row — removing the
/// entry drops the registrations, unlinking every listener — then emits
/// `SurfaceDestroyed`. Both tables are cleared before the event is emitted, and
/// that ordering is the whole soundness argument for deferral: a destroy queued
/// behind a running handler is delivered long after wlroots freed the surface,
/// so a lookup at delivery time would resolve the id to freed memory. Clearing
/// here means it simply misses.
///
/// Shared by `on_surface_destroy_generic` and the xwayland dissociate path,
/// which tear the same view down from two independent signals: the surface's
/// own `destroy`, and the window's `dissociate` (which runs before wlroots
/// frees the content surface). Gated on the session row, so whichever runs
/// second finds nothing and reports `false` instead of tearing down twice or
/// emitting a duplicate `SurfaceDestroyed`.
///
/// Returns whether a listener row was removed — whether this call owned the
/// teardown. Both callers emit only through this function, so a `false` return
/// means nothing was delivered either.
///
/// # Safety
///
/// `session` must be the `*const Session<'_, S>` for this run, valid for as
/// long as the linked registrations live.
unsafe fn remove_surface<S: Handlers>(session: *const Session<'_, S>, id: SurfaceId) -> bool {
    // SAFETY: the caller guarantees `session` names the live run.
    unsafe {
        (*session).runtime.forget_surface(id);
        let listeners = (*session).surfaces.borrow_mut().remove(&id);
        let Some(listeners) = listeners else {
            return false;
        };
        drop(listeners);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SurfaceDestroyed(id), deliver);
        true
    }
}

/// A tracked surface is about to be freed. Forget it *now*, whatever the
/// handler does.
unsafe extern "C" fn on_surface_destroy_generic<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `install_surface_listeners` into this surface's
    // `events.destroy`; the surface is still alive for the duration of the
    // emission. `_data` is deliberately unused (the signal carries a null
    // `data`), so identity comes from `BoundKind::Surface`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Surface(id) = (*bound).kind else {
            return;
        };

        // Removing the entry drops the registration that owns this very
        // `Bound`. `wl_signal_emit_mutable` advances past the firing listener
        // before calling us, so `bound` is dangling from here on and is not
        // touched again.
        remove_surface(session, id);
    }
}

/// A child sub-surface was added to a tracked surface's current state.
///
/// The parent is `BoundKind::Surface`. The child pointer rides the signal as the
/// `wlr_subsurface` the emission was made for: wlroots' `new_subsurface` signal
/// carries `struct wlr_subsurface *` (the header comment and the 0.20 emission
/// agree), and its `surface` field is the child `wlr_surface`. That child gets
/// its own generic id and listeners here, so a plain sub-surface — which no
/// role announce site ever reaches — is tracked too.
unsafe extern "C" fn on_new_subsurface<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `install_surface_listeners` into the parent surface's
    // `events.new_subsurface`; `data` is the live `wlr_subsurface` the emission
    // was made for, and `BoundKind::Surface` names the parent.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Surface(parent) = (*bound).kind else {
            return;
        };
        let subsurface = data.cast::<sys::wlr_subsurface>();
        if subsurface.is_null() {
            return;
        }
        let child_surface = (*subsurface).surface;
        if child_surface.is_null() {
            return;
        }
        let Some((child, newly_linked)) = install_surface_listeners(session, child_surface) else {
            return;
        };
        // Only a child this call actually linked is announced. A repeated
        // `new_subsurface` for one already tracked this run reports
        // `newly_linked == false` and is dropped, so `SubsurfaceCreated`
        // tracks a child being newly discovered rather than the signal's own
        // bookkeeping.
        if !newly_linked {
            return;
        }
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::SubsurfaceCreated(parent, child), deliver);
    }
}

/// A client created a decoration object for an already-announced toplevel.
unsafe extern "C" fn on_new_toplevel_decoration<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener
    // `register_toplevel_and_input` linked into
    // `wlr_xdg_decoration_manager_v1.events.new_toplevel_decoration`, whose
    // `session` is the `*const Session<'_, S>` paired with this
    // instantiation. The signal carries a `*mut wlr_xdg_toplevel_decoration_v1`,
    // live and fully initialised at the point wlroots announces it —
    // including `toplevel`, which is non-null here: a client can only reach
    // `get_toplevel_decoration` by naming a live toplevel resource, and
    // wlroots resolves that reference before emitting this signal.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let decoration = data.cast::<sys::wlr_xdg_toplevel_decoration_v1>();

        let toplevel = (*decoration).toplevel;
        if toplevel.is_null() {
            return;
        }
        let base = (*toplevel).base;
        if base.is_null() {
            return;
        }
        let surface = (*base).surface;
        if surface.is_null() {
            return;
        }
        // The id is looked up, not minted: `on_new_toplevel` already
        // attached one to this surface when the toplevel itself was
        // announced, and a decoration cannot exist for a toplevel that was
        // not — `get_toplevel_decoration` names an existing toplevel
        // resource. A miss here means the surface's id addon is somehow
        // absent, which this callback cannot recover from soundly (there is
        // no `ToplevelId` to key either table by), so the announcement is
        // dropped rather than minting a fresh, disconnected id.
        let Some(id) = toplevel_id_of_surface(surface) else {
            return;
        };
        let Some(raw) = NonNull::new(decoration) else {
            return;
        };

        // Two listeners, both keyed by `BoundKind::Toplevel` rather than by
        // re-deriving the id from `data` at callback time — the same
        // discipline `on_new_toplevel`'s five listeners follow, and for the
        // same underlying reason: `destroy` on this object may fire after
        // its `toplevel` field has already been cleared to null by wlroots,
        // at which point re-deriving the id from `(*decoration).toplevel`
        // would read a null pointer instead of resolving to anything.
        let request_mode = Registration::link_toplevel(
            &raw mut (*decoration).events.request_mode,
            on_decoration_request_mode::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let destroy = Registration::link_toplevel(
            &raw mut (*decoration).events.destroy,
            on_toplevel_decoration_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );

        let displaced = (*session).decorations.borrow_mut().insert(
            id,
            DecorationListeners {
                _request_mode: request_mode,
                _destroy: destroy,
            },
        );
        drop(displaced);

        (*session).runtime.record_decoration(id, raw);

        let deliver = (*session).deliver;
        // Nothing is told of a toplevel of an earlier run.
        let is_known = (*session).runtime.toplevel_entry(id).is_some();
        if is_known {
            (*session)
                .dispatcher
                .emit(&*session, Event::DecorationCreated(id), deliver);
        }

        // A decoration created *after* its toplevel's initial commit has
        // already missed `on_surface_commit`'s "the client never asked"
        // path, which runs once and has run. That ordering is legal: the
        // protocol only forbids `get_toplevel_decoration` once a buffer has
        // been attached, so a client may commit with no buffer, wait for
        // `xdg_surface.configure`, create its decoration, and wait for a
        // decoration configure before attaching one. Such a client that
        // never calls `set_mode` would then wait forever — nothing else
        // would ever answer it. So give the handler its say here instead,
        // through the same event, whenever the surface is already
        // initialized (which is exactly the "we are past that commit" case;
        // when it is false the commit path has not run yet and will handle
        // this decoration itself).
        //
        // `initialized`, not `initial_commit`: the latter is only true
        // during the commit that sets it, and this runs outside any commit.
        //
        // SAFETY: `toplevel_entry` resolves through the same table
        // `on_toplevel_destroy` purges before wlroots frees the toplevel, so
        // a present entry names a live one — and this runs from
        // `get_toplevel_decoration`, which wlroots only dispatches for a
        // toplevel resource the client still holds. `base` is set once at
        // role-object creation and never cleared while the toplevel lives
        // (`configure_toplevel` documents the same claim); it is null-checked
        // here anyway, since this path is reached from a client request
        // rather than from a wlroots callback that guarantees the role is
        // established. `unwrap_or(false)` makes a missing entry mean "not
        // initialized", which skips the emission — the safe direction, since
        // an id with no toplevel has nothing to answer.
        let initialized = (*session)
            .runtime
            .toplevel_entry(id)
            .map(|e| {
                let base = (*e.raw.as_ptr()).base;
                !base.is_null() && (*base).initialized
            })
            .unwrap_or(false);
        if initialized && !(*session).runtime.decoration_answered(id) {
            let requested = (*raw.as_ptr()).requested_mode;
            let preference = crate::decoration::requested_preference(requested);
            (*session).dispatcher.emit(
                &*session,
                Event::RequestDecorationMode(id, preference),
                deliver,
            );
        }
    }
}

/// The client asked for a decoration mode (`set_mode` on
/// `zxdg_toplevel_decoration_v1`, or the implicit request an `unset_mode`
/// leaves behind).
unsafe extern "C" fn on_decoration_request_mode<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel_decoration` into this decoration's
    // `events.request_mode`, unlinked (from `on_toplevel_decoration_destroy`
    // or `on_toplevel_destroy`) before the decoration or its toplevel is
    // freed. `_data` is deliberately unused, on the same "resolve by id
    // through the table the runtime already tracks" discipline
    // `on_toplevel_request_maximize` documents: the requested mode is read
    // from the decoration entry below, not from whatever wlroots put in
    // `data` for this signal.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };

        // The `mode_set_this_dispatch` flag is cleared in `deliver_all`,
        // immediately before it calls the handler — not here. See
        // `DecorationEntry::mode_set_this_dispatch`'s own doc for why that
        // placement, rather than this one, is what keeps clear-then-check
        // correct under deferral and reentrancy.
        let Some(decoration) = (*session).runtime.decoration_ptr(id) else {
            return;
        };
        let requested = (*decoration.as_ptr()).requested_mode;
        let preference = crate::decoration::requested_preference(requested);

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::RequestDecorationMode(id, preference),
            deliver,
        );
    }
}

/// The decoration object is about to be freed. Forget it *now*, whatever the
/// handler does — the same "purge before emitting, not after" rule
/// `on_toplevel_destroy` and `on_output_destroy` already follow. If the
/// toplevel dies first, `on_toplevel_destroy` has unlinked this, so the handler
/// is not told of the decoration then.
///
/// Unlinking both of this decoration's listeners is not optional cleanup:
/// wlroots' own `toplevel_decoration_handle_resource_destroy` emits
/// `events.destroy` and then **asserts both of the decoration's signal
/// listener lists are empty** (`wlr_xdg_decoration_v1.c`). A wrapper that
/// left either of these two linked past this point would abort wlroots on
/// every decoration a client destroys.
unsafe extern "C" fn on_toplevel_decoration_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel_decoration` into this decoration's
    // `events.destroy`; the decoration is still alive for the duration of
    // this emission. `_data` unused for the same reason
    // `on_toplevel_set_title` leaves its `_data` unused — the id comes from
    // `BoundKind::Toplevel`, set at link time, since re-deriving it from the
    // decoration's own `toplevel` field would read null if the toplevel
    // already died first.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };

        // The decoration dying first is the other of the two orders a
        // decoration and its toplevel can die in; see
        // `RuntimeInner::decorations`'s own doc. This is the half of the
        // purge owned by the decoration side — the toplevel, if still
        // alive, is entirely untouched.
        (*session).runtime.forget_decoration(id);
        let listeners = (*session).decorations.borrow_mut().remove(&id);
        drop(listeners);

        // Nothing is told of a toplevel of an earlier run.
        if (*session).runtime.toplevel_entry(id).is_some() {
            let deliver = (*session).deliver;
            (*session)
                .dispatcher
                .emit(&*session, Event::DecorationDestroyed(id), deliver);
        }
    }
}

/// Tell the handler what holds by the KDE protocol for `surface` now, if it is
/// a toplevel.
///
/// # Safety
///
/// `session` must be this run's, and `surface` a live `wlr_surface`.
unsafe fn tell_server_decoration<S: Handlers>(
    session: *const Session<'_, S>,
    surface: *mut sys::wlr_surface,
) {
    // SAFETY: the caller guarantees both.
    unsafe {
        let Some(id) = toplevel_id_of_surface(surface) else {
            return;
        };
        // A toplevel that is gone, or of an earlier run, leaves its id on the
        // surface.
        if (*session).runtime.toplevel_entry(id).is_none() {
            return;
        }
        let mode = (*session).runtime.server_decoration_mode(id);
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::ServerDecorationChanged(id, mode), deliver);
    }
}

/// A client made an object of the KDE protocol for a surface of any kind.
unsafe extern "C" fn on_new_server_decoration<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `register_toplevel_and_input` into
    // `wlr_server_decoration_manager.events.new_decoration`, which carries the
    // new `wlr_server_decoration`, complete, with its live surface.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let Some(raw) = NonNull::new(data.cast::<sys::wlr_server_decoration>()) else {
            return;
        };
        let surface = (*raw.as_ptr()).surface;
        let runtime = (*session).runtime;
        let mut table = runtime.inner.server_decorations.borrow_mut();
        let key = table.insert(surface, raw);
        drop(table);
        let mode = Registration::link_server_decoration(
            &raw mut (*raw.as_ptr()).events.mode,
            on_server_decoration_mode::<S>,
            (*bound).session,
            raw,
            key,
        );
        let destroy = Registration::link_server_decoration(
            &raw mut (*raw.as_ptr()).events.destroy,
            on_server_decoration_destroy::<S>,
            (*bound).session,
            raw,
            key,
        );
        let listeners = ServerDecorationListeners {
            _mode: mode,
            _destroy: destroy,
        };
        let displaced = (*session)
            .server_decorations
            .borrow_mut()
            .insert(raw, listeners);
        drop(displaced);
        tell_server_decoration(session, surface);
    }
}

/// The client asked for another mode, and wlroots has set it. It tells the
/// client after this.
unsafe extern "C" fn on_server_decoration_mode<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_server_decoration` into this object's
    // `events.mode`, so it is live, and its surface with it.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::ServerDecoration(raw, _) = (*bound).kind else {
            return;
        };
        let surface = (*raw.as_ptr()).surface;
        // Another one may have been made for the surface since.
        if (*session).runtime.newest_server_decoration(surface) == Some(raw) {
            tell_server_decoration(session, surface);
        }
    }
}

/// The object is about to be freed, by itself or with its surface. wlroots
/// aborts if one of its signals still has a listener after this.
unsafe extern "C" fn on_server_decoration_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_server_decoration` into this object's
    // `events.destroy`. The object is live during the emission, and so is its
    // surface: wlroots does this from the surface's own destroy signal at the
    // latest, before it finishes its addons.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::ServerDecoration(raw, key) = (*bound).kind else {
            return;
        };
        let surface = (*raw.as_ptr()).surface;
        let runtime = (*session).runtime;
        let was_newest = runtime.newest_server_decoration(surface) == Some(raw);
        runtime.inner.server_decorations.borrow_mut().remove(key);
        // `bound` is freed with this, and not touched again.
        let listeners = (*session).server_decorations.borrow_mut().remove(&raw);
        drop(listeners);
        if was_newest {
            tell_server_decoration(session, surface);
        }
    }
}

/// A client created a wlr-layer-shell surface (`get_layer_surface`). Give it
/// an id and a scene tree before anyone is told about it — mirrors
/// `on_new_toplevel` exactly, with `wlr_scene_layer_surface_v1_create` in
/// place of `wlr_scene_xdg_surface_create`, parented straight into the band
/// matching this surface's own [`Layer`] rather than the scene root — see
/// [`Layer`]'s own doc for the banded-tree design this places it into.
unsafe extern "C" fn on_new_layer_surface<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for the listener
    // `register_toplevel_and_input` linked into
    // `wlr_layer_shell_v1.events.new_surface`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal
    // carries a `*mut wlr_layer_surface_v1`, live and fully initialised —
    // its `surface` included — at the point wlroots announces it.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ls = data.cast::<sys::wlr_layer_surface_v1>();
        let surface = (*ls).surface;
        if surface.is_null() {
            return;
        }

        // The id lives on the surface's addon set, mirroring
        // `on_new_toplevel`'s identical choice and for the identical
        // reason: the role object itself carries no addon set of its own.
        let id = LayerSurfaceId(ensure_id_raw(&raw mut (*surface).addons));

        // No scene to insert into if `init_graphics` was never called.
        // Drop the announcement rather than dereference a null tree — the
        // same choice `on_new_toplevel` makes for the identical situation.
        let layer = Layer::from_raw((*ls).pending.layer.0);
        let Some(band) = (*session).runtime.layer_band_ptr(layer) else {
            return;
        };

        let scene_layer_surface = sys::wlr_scene_layer_surface_v1_create(band.as_ptr(), ls);
        let Some(scene_layer_surface) = NonNull::new(scene_layer_surface) else {
            return;
        };
        let Some(scene_tree) = NonNull::new((*scene_layer_surface.as_ptr()).tree) else {
            // m-2/N-4: this abandons the `wlr_scene_layer_surface_v1` wlroots
            // just allocated on this path, exactly as `on_new_toplevel` does
            // for the identical situation — deliberately, not an oversight.
            //
            // An earlier fix instead called `libc::free` on it, reasoning
            // that disassembly of `wlr_scene_layer_surface_v1_create` in
            // `libwlroots-0.20.so` shows it allocated with a bare
            // `calloc(1, sizeof(*scene_layer_surface))` and no listener
            // linked into it yet on this path — so freeing was sound today.
            // Re-review reverted that: the path is unreachable in the
            // shipped binary (every real way `tree` could end up null
            // already frees the struct and returns null itself, before this
            // crate ever sees a non-null pointer here), so the fix traded a
            // hypothetical leak for a hard runtime dependency (`libc`) added
            // to the published crate on the eve of its freeze, and inverted
            // `on_new_toplevel`'s own precedent for no live benefit. Worse,
            // the trade only gets worse if wlroots ever *does* change shape
            // here: the most plausible way `tree` becomes null on some
            // future version is a reordering that leaves other state
            // (listeners, the subsurface tree) partially set up, and a bare
            // `libc::free` on that is a use-after-free on the next signal
            // emission, not merely a leak. A leak is the safe failure mode
            // for a guard that exists only for a future this crate cannot
            // observe.
            return;
        };
        let Some(raw) = NonNull::new(ls) else {
            return;
        };

        // Four listeners, all with a null liveness flag: each is dropped
        // from inside the destroy emission, while the object is still
        // alive — the same reasoning `on_new_toplevel`'s five listeners
        // document. `commit`/`map`/`unmap` are the base `wlr_surface`'s
        // signals (wlr-layer-shell has no signals of its own for these, the
        // same "role object defers to its surface" shape xdg-shell has),
        // carrying `id` in `BoundKind::Layer` rather than trusting `data` — see
        // that variant's own doc for why.
        let commit = Registration::link_layer(
            &raw mut (*surface).events.commit,
            on_layer_surface_commit::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let map = Registration::link_layer(
            &raw mut (*surface).events.map,
            on_layer_surface_map::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let unmap = Registration::link_layer(
            &raw mut (*surface).events.unmap,
            on_layer_surface_unmap::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        let destroy = Registration::link_layer(
            &raw mut (*ls).events.destroy,
            on_layer_surface_destroy::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );
        // The fifth listener: popups created on this layer surface — a panel's
        // menu. This is the *only* place a layer popup's parent is knowable:
        // the client creates it with `xdg_surface.get_popup(parent = NULL)` and
        // reparents it with `zwlr_layer_surface_v1.get_popup` afterwards, so at
        // shell level it has no parent at all.
        let new_popup = Registration::link_layer(
            &raw mut (*ls).events.new_popup,
            on_new_popup::<S>,
            (*bound).session,
            std::ptr::null(),
            id,
        );

        let displaced = (*session).layers.borrow_mut().insert(
            id,
            LayerSurfaceListeners {
                _commit: commit,
                _map: map,
                _unmap: unmap,
                _destroy: destroy,
                _new_popup: new_popup,
            },
        );
        drop(displaced);

        (*session)
            .runtime
            .record_layer_surface(id, raw, scene_tree, scene_layer_surface, layer);

        // The generic surface view, alongside the role view just recorded.
        let _ = install_surface_listeners(session, surface);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::NewLayerSurface(id), deliver);
    }
}

unsafe extern "C" fn on_layer_surface_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_layer_surface` into this surface's
    // `events.commit`, unlinked (from `on_layer_surface_destroy`) before the
    // surface is freed. `_data` unused: the id comes from `BoundKind::Layer`,
    // the same "resolve by the id carried at link time, not by re-deriving
    // it from `data`" discipline `BoundKind::Layer`'s own doc states and that
    // `on_layer_surface_map`/`_unmap`/`_destroy` already follow — commit is
    // brought into line here too (m-1) rather than staying the one
    // exception, even though `data` really is this surface for the commit
    // signal specifically and re-deriving from it was not itself a live
    // bug.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Layer(id) = (*bound).kind else {
            return;
        };
        let Some(raw) = (*session).runtime.layer_surface_ptr(id) else {
            return;
        };

        // Reparent into the current layer's band if it changed since this
        // surface was placed (M-2): a client may send `set_layer` after
        // mapping, and the band it lands in is structural, not something a
        // handler can fix after the fact — see [`Layer`]'s own doc. Read
        // from `current`, which this commit has just populated; done before
        // the handler runs so a handler that positions this surface
        // (`Runtime::set_layer_surface_position`) sees it already in its
        // final band.
        let layer = Layer::from_raw((*raw.as_ptr()).current.layer.0);
        (*session)
            .runtime
            .reparent_layer_surface_if_changed(id, layer);

        // Delivered for **every** commit, not only the first — see
        // `Event::LayerSurfaceCommit`'s own doc for why. A handler running
        // from this event sees `initialized` already true (the same
        // argument `on_surface_commit` makes for `base.initialized`), so a
        // `Runtime::configure_layer_surface` call made from inside it takes
        // the immediate branch regardless of what happens below.
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::LayerSurfaceCommit(id), deliver);

        // The first point at which flushing a staged configure is safe —
        // see `layer.rs`'s own module doc for the full argument. If the
        // handler above already answered through
        // `Runtime::configure_layer_surface` (now immediate, since
        // `initialized` is true), that call already cleared this, so
        // `take_staged_layer_configure` finds nothing and this is a no-op
        // rather than a second, stale configure.
        //
        // Gated on `!in_handler()` for the same reason `on_surface_commit`'s
        // decoration synthesis is: this reads `take_staged_layer_configure`
        // *after* the `LayerSurfaceCommit` emit above and assumes it delivered
        // synchronously — that the handler has already had its chance to stage
        // (or immediately send) a configure. That holds on the only path a
        // public API reaches, a commit driven from the event loop with no
        // handler on the stack. If this callback ever fired re-entrantly from
        // inside a running handler, `emit` would queue `LayerSurfaceCommit`
        // for `deliver_all` and return before the handler ran, so flushing
        // here would send a stale (or absent) configure ahead of the answer
        // the deferred handler is about to make. In that case the flush is
        // skipped; the queued `LayerSurfaceCommit` still reaches the handler
        // through `deliver_all`, and any configure it stages is flushed by the
        // next non-nested commit. No public API produces that nested commit
        // today, so this is latent — the gate keeps it that way.
        if !crate::dispatch::in_handler()
            && (*raw.as_ptr()).initial_commit
            && let Some((width, height)) = (*session).runtime.take_staged_layer_configure(id)
        {
            sys::wlr_layer_surface_v1_configure(raw.as_ptr(), width, height);
        }
    }
}

unsafe extern "C" fn on_layer_surface_map<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_toplevel_map` — linked by `on_new_layer_surface`
    // into this surface's `events.map`, which wlroots emits with a **null**
    // `data`, so the id comes from `BoundKind::Layer`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Layer(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::LayerSurfaceMapped(id), deliver);
    }
}

unsafe extern "C" fn on_layer_surface_unmap<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_layer_surface_map`, on `events.unmap`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Layer(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::LayerSurfaceUnmapped(id), deliver);
    }
}

/// A layer surface is about to be freed. Forget it *now*, whatever the
/// handler does — mirrors `on_toplevel_destroy` exactly.
unsafe extern "C" fn on_layer_surface_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_layer_surface` into the layer surface's own
    // `events.destroy`; the layer surface is still alive for the duration
    // of the emission. `_data` unused: the id comes from `BoundKind::Layer`,
    // the same "resolve by id carried at link time, not by re-deriving it"
    // discipline `on_toplevel_destroy` follows.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Layer(id) = (*bound).kind else {
            return;
        };

        // Purge before emitting — the same ordering argument
        // `on_toplevel_destroy` and `on_output_destroy` both make: a
        // destroy queued behind a running handler is delivered long after
        // wlroots freed the object, so resolving at delivery time would
        // dereference freed memory. Clearing here means it simply misses.
        (*session).runtime.forget_layer_surface(id);
        let listeners = (*session).layers.borrow_mut().remove(&id);
        drop(listeners);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::LayerSurfaceDestroyed(id), deliver);
    }
}

/// A client created an `xdg_popup` on a toplevel, on a layer surface, or on
/// another popup. Give it an id and a scene subtree before anyone is told about
/// it — mirrors `on_new_toplevel` exactly, with the parent's own tree in place
/// of the toplevel band.
///
/// Linked into three signals, never into `wlr_xdg_shell.events.new_popup`: at
/// shell level a layer-shell popup still has `parent == NULL` (the client sets
/// it with `zwlr_layer_surface_v1.get_popup` after `xdg_surface.get_popup`), so
/// the parent is knowable only from the parent-scoped signal. Which of the three
/// this emission came from is read out of the `Bound`'s kind — see
/// [`popup_parent_from_slots`].
unsafe extern "C" fn on_new_popup<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: wlroots invokes this only for listeners this file linked into a
    // parent's `events.new_popup`, whose `session` is the
    // `*const Session<'_, S>` paired with this instantiation. The signal carries
    // a `*mut wlr_xdg_popup`, live and fully initialised — its `base` and
    // `base->surface` included — at the point wlroots announces it.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let popup = data.cast::<sys::wlr_xdg_popup>();
        if popup.is_null() {
            return;
        }
        let base = (*popup).base;
        if base.is_null() {
            return;
        }
        let surface = (*base).surface;
        if surface.is_null() {
            return;
        }

        // Which parent this listener belongs to. Never `(*popup).parent`: it is
        // NULL for a layer-shell popup at exactly this moment. The listener
        // carries exactly one of the three parent kinds in its `BoundKind`.
        let Some(parent) = popup_parent_from_slots(&(*bound).kind) else {
            return;
        };

        // The id lives on the surface's addon set, which is the only one that
        // exists here and the one that dies with the popup — the identical
        // choice `on_new_toplevel` and `on_new_layer_surface` make, and for the
        // identical reason: the role object carries no addon set of its own.
        let id = PopupId(ensure_id_raw(&raw mut (*surface).addons));

        // The parent's scene tree is this popup's parent tree, which is what
        // makes a popup stack with its parent for free and what makes
        // `Runtime::leaf_surface_at` resolve clicks on it — including the
        // session-lock isolation gate — without a line of new code here. No
        // parent tree means the parent is gone or graphics were never
        // initialised; drop the announcement rather than dereference a null,
        // the same choice `on_new_toplevel` makes for the same situation.
        let parent_tree = match parent {
            PopupParent::Toplevel(t) => (*session).runtime.toplevel_entry(t).map(|e| e.tree),
            PopupParent::Layer(ls) => (*session).runtime.layer_surface_scene_ptr(ls),
            PopupParent::Popup(p) => (*session).runtime.popup_tree(p),
        };
        let Some(parent_tree) = parent_tree else {
            return;
        };

        let tree = sys::wlr_scene_xdg_surface_create(parent_tree.as_ptr(), base);
        let Some(tree) = NonNull::new(tree) else {
            return;
        };
        let Some(raw) = NonNull::new(popup) else {
            return;
        };

        // Six listeners, all with a null liveness flag: each is dropped from
        // inside the popup's own destroy emission, while the object is still
        // alive, which is a stronger guarantee than any flag (see
        // `Registration::drop`).
        //
        // Every one of them carries `id` in its own `BoundKind::Popup` rather than
        // recovering it from `data` at callback time — see `BoundKind::Popup`'s own
        // doc for the argument, which is the one `BoundKind::Toplevel` already
        // makes plus one unverifiable case more.
        let commit = Registration::link_popup(
            &raw mut (*surface).events.commit,
            on_popup_commit::<S>,
            (*bound).session,
            id,
        );
        let map = Registration::link_popup(
            &raw mut (*surface).events.map,
            on_popup_map::<S>,
            (*bound).session,
            id,
        );
        let unmap = Registration::link_popup(
            &raw mut (*surface).events.unmap,
            on_popup_unmap::<S>,
            (*bound).session,
            id,
        );
        let destroy = Registration::link_popup(
            &raw mut (*popup).events.destroy,
            on_popup_destroy::<S>,
            (*bound).session,
            id,
        );
        let reposition = Registration::link_popup(
            &raw mut (*popup).events.reposition,
            on_popup_reposition::<S>,
            (*bound).session,
            id,
        );
        // Nested chains: a submenu is a popup whose parent is this popup, and
        // this is the signal that announces it with *this* popup's id in the
        // `Bound`.
        let new_popup = Registration::link_popup(
            &raw mut (*base).events.new_popup,
            on_new_popup::<S>,
            (*bound).session,
            id,
        );

        let displaced = (*session).popups.borrow_mut().insert(
            id,
            PopupListeners {
                _commit: commit,
                _map: map,
                _unmap: unmap,
                _destroy: destroy,
                _reposition: reposition,
                _new_popup: new_popup,
            },
        );
        drop(displaced);

        (*session).runtime.record_popup(id, raw, tree, parent);

        // The generic surface view, alongside the role view just recorded.
        let _ = install_surface_listeners(session, surface);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::NewPopup(id), deliver);
    }
}

/// A popup's surface committed. Answer its **first** commit, which xdg-shell
/// requires or the popup never maps.
///
/// A near-copy of `on_surface_commit`'s skeleton, minus the decoration
/// synthesis (a popup has no decoration): gate on `initial_commit`, emit, then
/// schedule a configure unconditionally. The schedule goes through
/// `Popup::send_configure`, which is what refuses to call
/// `wlr_xdg_surface_schedule_configure` before `initialized` — this
/// distribution ships wlroots without `NDEBUG`, so an early call aborts the
/// process (see `layer.rs`'s module doc for the confirmed hazard).
unsafe extern "C" fn on_popup_commit<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_popup` into this surface's `events.commit`, and
    // unlinked (from `on_popup_destroy`) before the surface is freed. `_data` is
    // deliberately unused: the id comes from `BoundKind::Popup`, the same
    // resolve-by-the-id-carried-at-link-time discipline
    // `on_layer_surface_commit` follows.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Popup(id) = (*bound).kind else {
            return;
        };
        let Some(raw) = (*session).runtime.popup_raw(id) else {
            return;
        };
        let base = (*raw.as_ptr()).base;
        if base.is_null() || !(*base).initial_commit {
            return;
        }

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::PopupInitialCommit(id), deliver);

        // The unconditional answer. `deliver_all`'s own arm also schedules one
        // after the handler runs; wlroots coalesces the two into a single
        // configure, so this is the belt to that arm's braces — and it is what
        // answers the commit at all when the event was *deferred* (queued behind
        // an outer handler), where the arm has not run yet.
        if let Some(popup) = (*session).runtime.popup(id) {
            popup.send_configure();
        }
    }
}

/// The popup has a buffer.
unsafe extern "C" fn on_popup_map<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_popup` into this surface's `events.map`.
    // `_data` is deliberately unused: wlroots emits `wlr_surface.events.map`
    // with a **null** `data`, so the id must come from `BoundKind::Popup` — the
    // identical argument `on_toplevel_map` makes.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Popup(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::PopupMapped(id), deliver);
    }
}

/// The popup's buffer went away.
unsafe extern "C" fn on_popup_unmap<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_popup_map` — `wlr_surface.events.unmap` is the other
    // signal wlroots emits with a null `data`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Popup(id) = (*bound).kind else {
            return;
        };
        (*session).runtime.popup_leaves_grab(id);
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::PopupUnmapped(id), deliver);
    }
}

/// The client sent `xdg_popup.reposition`.
///
/// wlroots has already written the new rules into `scheduled.rules` and set its
/// own reposition-token field; all this crate does is tell the handler, so it
/// can re-run its constraint computation. wlroots sends the
/// `xdg_popup.repositioned` event itself — nothing here forges one.
unsafe extern "C" fn on_popup_reposition<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_popup` into `wlr_xdg_popup.events.reposition`;
    // the popup is alive for the duration of the emission. `_data` is
    // deliberately unused: whether this signal carries a non-null `data` was not
    // verifiable from the shipped artefacts, and `BoundKind::Popup` makes the
    // question moot — see that variant's own doc.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Popup(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::PopupReposition(id), deliver);
    }
}

/// A popup is about to be freed. Forget it *now*, whatever the handler does.
unsafe extern "C" fn on_popup_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_popup` into `wlr_xdg_popup.events.destroy`; the
    // popup is still alive for the duration of the emission. `_data` unused for
    // the reason `on_popup_reposition` gives.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Popup(id) = (*bound).kind else {
            return;
        };

        // Both tables are cleared before the event is emitted, and that ordering
        // is the whole soundness argument for deferral: a destroy queued behind
        // a running handler is delivered long after wlroots freed the object, so
        // a lookup at delivery time would resolve the id to freed memory.
        // Clearing here means it simply misses — the identical argument
        // `on_toplevel_destroy` makes.
        //
        // Removing the entry drops every registration it holds, one of which
        // owns this very `Bound`. `wl_signal_emit_mutable` advances past the
        // firing listener before calling us, so that is exactly what it exists
        // to tolerate; `bound` is dangling from here on and is not touched
        // again.
        //
        // The scene subtree is **not** destroyed. It is a child of the parent's
        // tree, and wlroots frees a tree's children recursively — calling
        // `wlr_scene_node_destroy` here would be the double free
        // `Runtime::forget_toplevel`'s own comment describes. `forget_popup`
        // drops the pointer and nothing more.
        (*session).runtime.forget_popup(id);
        let listeners = (*session).popups.borrow_mut().remove(&id);
        drop(listeners);

        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::PopupDestroyed(id), deliver);
    }
}

/// The client asked to (un)maximize.
unsafe extern "C" fn on_toplevel_request_maximize<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into `wlr_xdg_toplevel.events.
    // request_maximize`, unlinked from `on_toplevel_destroy` before the
    // toplevel is freed. `_data` is deliberately unused: this crate reads
    // the requested state through the toplevel entry the runtime already
    // tracks — the same "do not trust `data`'s identity, resolve by id
    // instead" discipline `on_toplevel_set_title` and its siblings already
    // follow, applied here to the *payload* rather than just the id, so
    // this callback makes no claim at all about what wlroots puts in
    // `data` for this signal.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let Some(entry) = (*session).runtime.toplevel_entry(id) else {
            return;
        };
        let maximize = (*entry.raw.as_ptr()).requested.maximized;
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::RequestMaximize(id, maximize), deliver);
    }
}

/// The client asked to (un)fullscreen.
unsafe extern "C" fn on_toplevel_request_fullscreen<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: as for `on_toplevel_request_maximize`, on `wlr_xdg_toplevel.
    // events.request_fullscreen`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let Some(entry) = (*session).runtime.toplevel_entry(id) else {
            return;
        };
        let fullscreen = (*entry.raw.as_ptr()).requested.fullscreen;
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::RequestFullscreen(id, fullscreen), deliver);
    }
}

/// The client asked to be minimized.
unsafe extern "C" fn on_toplevel_request_minimize<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into `wlr_xdg_toplevel.events.
    // request_minimize`, which has no data. Only the id, from
    // `BoundKind::Toplevel`, is needed: `requested.minimized` can only have
    // become true.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::RequestMinimize(id), deliver);
    }
}

/// Interactive move request.
unsafe extern "C" fn on_toplevel_request_move<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into `wlr_xdg_toplevel.events.
    // request_move`. `_data` carries a `wlr_xdg_toplevel_move_event` (seat +
    // serial), deliberately ignored: this crate does not forward them to
    // the consumer, by design — see `ToplevelHandler::request_move`'s own
    // doc. Only the id, from `BoundKind::Toplevel`, is needed.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::RequestMove(id), deliver);
    }
}

/// Interactive resize request.
unsafe extern "C" fn on_toplevel_request_resize<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into `wlr_xdg_toplevel.events.
    // request_resize`, whose `data` is a live `wlr_xdg_toplevel_resize_event`
    // (`wlr_xdg_shell.h`) for the duration of this emission. Seat and serial
    // are ignored for the same reason `on_toplevel_request_move` ignores
    // them; only `edges` is read. Guarded against null anyway, on the same
    // "an `extern "C"` frame does not get to panic" footing as every other
    // callback in this file — reading a null pointer would abort the
    // process just as surely as a panic would.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let event = data.cast::<sys::wlr_xdg_toplevel_resize_event>();
        let edges = if event.is_null() {
            crate::Edges::default()
        } else {
            crate::Edges::from_xdg((*event).edges)
        };
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::RequestResize(id, edges), deliver);
    }
}

/// The client asked for its window menu.
unsafe extern "C" fn on_toplevel_request_show_window_menu<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_toplevel` into `wlr_xdg_toplevel.events.
    // request_show_window_menu`, whose `data` is a live
    // `wlr_xdg_toplevel_show_window_menu_event` (`wlr_xdg_shell.h`) for the
    // duration of this emission. Seat and serial are deliberately dropped —
    // this crate does not forward them, by design — and only `x`/`y` is read.
    // A null `data` drops the event outright rather than fabricating a menu
    // open at the origin: an abnormal emission names no position, and (0, 0)
    // would be a real position the client never asked for. Guarded on the
    // same "an `extern "C"` frame does not get to panic, and reading a null
    // pointer would abort just as surely" footing as
    // `on_toplevel_request_resize`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let BoundKind::Toplevel(id) = (*bound).kind else {
            return;
        };
        let event = data.cast::<sys::wlr_xdg_toplevel_show_window_menu_event>();
        if event.is_null() {
            return;
        }
        let (x, y) = ((*event).x, (*event).y);
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::RequestShowWindowMenu(id, x, y), deliver);
    }
}

/// One live input device: its own liveness flag, its keyboard/pointer
/// identity (for pruning `Runtime`'s counts on destroy), and every
/// registration linked against it.
///
/// # Why this exists, and why the destroy path is synchronous
///
/// A device can be unplugged mid-run independently of the backend dying —
/// nothing else in this crate ties a keyboard or pointer's lifetime to
/// anything longer-lived. wlroots 0.20's `wlr_input_device_finish` — called
/// by `wlr_keyboard_finish`/`wlr_pointer_finish`, which every backend's own
/// device-removal path calls — does this, in order (confirmed against
/// wlroots 0.20's own `types/wlr_input_device.c`, `types/wlr_keyboard.c` and
/// `types/wlr_pointer.c`):
///
/// 1. `wl_signal_emit_mutable(&device->events.destroy, device)`
/// 2. `assert(wl_list_empty(&device->events.destroy.listener_list))`
/// 3. (keyboard/pointer only) `assert(wl_list_empty(&kb->events.key...))`,
///    and likewise for `modifiers`/`motion`/`motion_absolute`/`button` and
///    every other per-type signal.
///
/// Both asserts are **live** in the installed libwlroots (confirmed via
/// `nm`/`strings` on the shared library this crate links against — this is
/// not a debug-only check). Merely recording that the device died (clearing
/// a `Cell<bool>`, as this crate's earlier drafts did) does nothing to
/// satisfy either assert: they fire regardless of what *our* code does,
/// because they inspect wlroots' own intrusive lists, not any flag of ours.
/// The only thing that keeps them from firing is unlinking every listener on
/// the device **synchronously, from inside step 1's emission** — which is
/// exactly `on_input_destroy`'s job: it removes this `InputDevice` from
/// `Session::inputs`, and dropping it drops `_destroy` (this very listener —
/// sound because `wl_signal_emit_mutable` has already advanced its cursor
/// past the firing listener, the same idiom `on_toplevel_destroy` and
/// `on_output_destroy` already rely on) and every listener in `_listeners`,
/// unlinking all of them before step 2 or 3 can observe otherwise. Skipping
/// this — as an earlier draft of this file did, relying on `alive` alone —
/// means the first real hot-unplug, or a VT switch (`libinput_suspend`
/// emits `LIBINPUT_EVENT_DEVICE_REMOVED` for every device), reaches
/// `__assert_fail` and aborts the whole compositor process.
///
/// `alive` is kept anyway, as a **backstop only**: if `on_input_destroy`
/// somehow failed to find this entry (a bug in the key it looks up by, say),
/// `alive` at least keeps `Registration::drop` — reached only later, when
/// `Session` itself tears down — from unlinking against memory wlroots may
/// have already freed by then. It is not, and cannot be, a substitute for
/// the synchronous removal above.
struct InputDevice {
    /// This device's keyboard identity, if it is one — recorded so
    /// `on_input_destroy` can call [`Runtime::forget_keyboard`] and keep
    /// [`Runtime::has_keyboard`] truthful once this device is gone.
    keyboard: Option<NonNull<sys::wlr_keyboard>>,
    /// As `keyboard`, for [`Runtime::forget_pointer`]/[`Runtime::has_pointer`].
    pointer: Option<NonNull<sys::wlr_pointer>>,
    /// This device's tablet identity, if it is one — recorded so
    /// `on_input_destroy` can sweep the tools it announced out of the
    /// runtime's tablet table before wlroots frees the device.
    tablet: Option<NonNull<sys::wlr_tablet>>,
    /// This device's touch identity, if it is one — recorded so
    /// `on_input_destroy` can call [`Runtime::forget_touch`] and keep
    /// [`Runtime::has_touch`] truthful once this device is gone.
    touch: Option<NonNull<sys::wlr_touch>>,
    /// This device's switch identity, if it is one — recorded so
    /// `on_input_destroy` can call [`Runtime::forget_switch`] and keep
    /// [`Runtime::has_switch`] truthful once this device is gone.
    switch: Option<NonNull<sys::wlr_switch>>,
    /// This device's pad identity, if it is one — recorded so
    /// `on_input_destroy` can evict it from the runtime's pad set.
    pad: Option<NonNull<sys::wlr_tablet_pad>>,
    _destroy: Registration,
    /// The device's own signals: two for a keyboard (`key`, `modifiers`),
    /// twelve for a pointer (`motion`, `motion_absolute`, `button`, `axis`,
    /// and the eight swipe/pinch/hold phase signals), four for a tablet
    /// (`axis`, `proximity`, `tip`, `button`), three for a pad (`button`,
    /// `ring`, `strip`), five for a touch (`down`, `up`, `motion`, `cancel`,
    /// `frame`), one for a switch (`toggle`), zero for a device type this
    /// crate does not yet wire up (the destroy watch above is still linked,
    /// so this entry is still found and removed on destroy even for an
    /// ignored device type).
    _listeners: Vec<Registration>,
    /// See this struct's own doc for why this is a backstop, not the
    /// primary mechanism.
    ///
    /// `Rc`, not `Box`, for the same reason [`Backend::alive`] is: the flag's
    /// address must survive this struct moving — `Session::inputs` is a
    /// `HashMap`, which reallocates — because every other field's
    /// `Registration` holds a raw pointer into it.
    ///
    /// **Declared last so it drops last.** `_destroy` and `_listeners` consult
    /// this flag from their own `Registration::drop`; were `alive` to drop
    /// first (freeing the `Cell` it owns), those reads would be a
    /// use-after-free. Field drop runs in declaration order, so keeping this
    /// after every `Registration` that points at it is what makes a bulk drop
    /// of `Session::inputs` (a run ending with a device still attached — e.g.
    /// a keyboard live at shutdown, or an injected virtual keyboard) unlink
    /// cleanly instead of skipping the unlink against a freed flag and
    /// tripping wlroots' `wlr_input_device_finish` list-empty assert.
    #[allow(dead_code)]
    alive: Rc<Cell<bool>>,
}

/// Recompute and push the seat's capabilities from what `runtime` currently
/// has recorded. Called from both `on_new_input` (a device arrived) and
/// `on_input_destroy` (one left) — a seat that still advertises a keyboard
/// or pointer capability after the only one of that kind was unplugged is
/// exactly the same bug `has_keyboard`/`has_pointer` exist to prevent on the
/// way in.
///
/// A no-op with no seat.
///
/// `pub(crate)`, not private: [`Runtime::enable_test_touch`] (`runtime.rs`)
/// also needs to trigger this recompute, from outside this module, the
/// instant the test-touch flag is set — see that method's own doc for why a
/// deferred recompute (waiting for the next device add/remove) is not good
/// enough.
pub(crate) fn update_seat_capabilities(runtime: &Runtime) {
    let Some(seat) = runtime.seat_ptr() else {
        return;
    };
    let mut caps = 0;
    if runtime.has_pointer() {
        caps |= WL_SEAT_CAPABILITY_POINTER;
    }
    if runtime.has_keyboard() {
        caps |= WL_SEAT_CAPABILITY_KEYBOARD;
    }
    // Either a tracked touch device or the test-harness stand-in: both mean
    // the seat can do touch (see `Runtime::enable_test_touch` for why the
    // flag is not subsumed by the device count).
    if runtime.has_touch() || runtime.test_touch_enabled() {
        caps |= WL_SEAT_CAPABILITY_TOUCH;
    }
    caps |= runtime.inner.kept_capabilities.get();
    // SAFETY: the seat is this runtime's own (created by `create_seat`) and
    // live for as long as this runtime can be used.
    unsafe { sys::wlr_seat_set_capabilities(seat.as_ptr(), caps) };
}

/// The layout-agnostic, unshifted keysym for `keycode` (evdev numbering) on
/// `kb`'s **compiled keymap** — fixed at layout 0, level 0, deliberately not
/// `kb`'s live `xkb_state`. See [`KeyEvent::keysym`] for why: reading through
/// `xkb_state` would report whatever layout group the user last switched to,
/// which is exactly the layout-*dependence* this function exists to avoid.
///
/// `0` (`XKB_KEY_NoSymbol`) if `kb` has no compiled keymap, or the key has no
/// symbol at layout 0 level 0.
///
/// # Safety
///
/// `kb` must be a live `wlr_keyboard`.
unsafe fn keysym_for_keycode(kb: *mut sys::wlr_keyboard, keycode: u32) -> u32 {
    // SAFETY: the caller guarantees `kb` is live, so `kb.keymap` (when
    // non-null) is a live, immutable-for-the-process-of-reading `xkb_keymap`
    // — wlroots only replaces it wholesale via `wlr_keyboard_set_keymap`,
    // never mutates it in place, and that call cannot run concurrently with
    // this one (wlroots' event loop is single-threaded). `syms` is a live
    // stack local for the out-parameter.
    unsafe {
        let keymap = (*kb).keymap;
        if keymap.is_null() {
            return 0;
        }
        let xkb_keycode = keycode + 8; // evdev -> xkb numbering
        let mut syms: *const xkbcommon_sys::xkb_keysym_t = std::ptr::null();
        let count = xkbcommon_sys::xkb_keymap_key_get_syms_by_level(
            keymap,
            xkb_keycode,
            0,
            0,
            &raw mut syms,
        );
        if count <= 0 || syms.is_null() {
            return 0;
        }
        // SAFETY: `count > 0` and a non-null `syms` together mean
        // `xkb_keymap_key_get_syms_by_level` wrote a valid array of at least
        // one `xkb_keysym_t`, per its own contract; reading the first
        // element is always in bounds.
        *syms
    }
}

/// Whether a key with this symbol is for the ones after it, and so leaves alone what is latched.
fn is_modifier(keysym: u32) -> bool {
    // Shift to Hyper, those of ISO 9995, Mode_switch and Num_Lock.
    matches!(keysym, 0xffe1..=0xffee | 0xfe01..=0xfe13 | 0xff7e | 0xff7f)
}

/// What `wlr_keyboard_get_modifiers` would say if these were the modifiers of `kb`.
///
/// # Safety
///
/// `kb` must be live.
pub(crate) unsafe fn modifier_mask(
    kb: NonNull<sys::wlr_keyboard>,
    modifiers: ModifierState,
) -> u32 {
    // Not what is locked: a shortcut is the same with a lock on.
    let down = modifiers.depressed | modifiers.latched;
    // SAFETY: the caller's.
    let indexes = unsafe { (*kb.as_ptr()).mod_indexes };
    let bits = indexes.iter().enumerate();
    let is_down = |index: u32| down.checked_shr(index).is_some_and(|rest| rest & 1 != 0);
    bits.filter(|(_, index)| is_down(**index))
        .fold(0, |mask, (bit, _)| mask | 1 << bit)
}

/// A client created a virtual keyboard. Attach its embedded `wlr_keyboard` to
/// the seat exactly as a physical keyboard from the backend would be, so the
/// seat gains keyboard capability and its enter/key events mint input serials
/// (which `wl_data_device.set_selection` and other serial-gated requests
/// require). Teardown reuses [`on_input_destroy`], keyed by the keyboard's base
/// input device, when the client destroys the virtual keyboard.
unsafe extern "C" fn on_new_virtual_keyboard<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked into
    // `wlr_virtual_keyboard_manager_v1.events.new_virtual_keyboard`, whose data
    // is a live `wlr_virtual_keyboard_v1`. Its embedded `keyboard` and that
    // keyboard's `base` input device are live and fully initialised when
    // wlroots announces it; the base's `events.destroy` fires when the client
    // destroys the virtual keyboard, handled by `on_input_destroy` under the
    // same `device as usize` key inserted here.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let vk = data.cast::<sys::wlr_virtual_keyboard_v1>();
        // Null-checked before the first deref: the manager contract always
        // carries the object, but a null `data` must miss rather than trap.
        debug_assert!(
            !data.is_null(),
            "new_virtual_keyboard emitted with null data"
        );
        let Some(vk) = NonNull::new(vk) else {
            return;
        };
        let kb = &raw mut (*vk.as_ptr()).keyboard;
        let device = &raw mut (*vk.as_ptr()).keyboard.base;
        let runtime = (*session).runtime;
        // First, so that it is known not to count while the session is locked.
        let id = runtime.record_virtual_keyboard(vk);
        if runtime.is_session_locked() {
            ask_about_virtual_input(session, crate::VirtualDevice::Keyboard(id));
        }

        // Single-seat assumption: the injected keyboard is attached to this
        // runtime's only seat, not to `(*vk).seat` (the seat the client named
        // in `create_virtual_keyboard`). Sound because this crate creates
        // exactly one seat, so the two are necessarily the same. A future
        // multi-seat crate must compare `(*vk).seat` against the target seat
        // here instead of attaching unconditionally.

        let alive = Rc::new(Cell::new(true));
        let destroy = Registration::link_bare(
            &raw mut (*device).events.destroy,
            on_input_destroy::<S>,
            (*bound).session,
            &raw const *alive,
        );

        // No keymap set here: the virtual-keyboard protocol delivers the
        // client's own keymap to `kb`. It is no one's keyboard until then, or the
        // input method is told that there is no keymap: see `on_keymap`.
        sys::wlr_keyboard_set_repeat_info(kb, 25, 600);
        let kb_nn = NonNull::new_unchecked(kb);
        runtime.record_keyboard(kb_nn);

        let listeners = vec![
            Registration::link(
                &raw mut (*kb).events.key,
                on_key::<S>,
                (*bound).session,
                &raw const *alive,
                std::ptr::null(),
                BoundKind::Keyboard(kb_nn),
            ),
            Registration::link_bare(
                &raw mut (*kb).events.keymap,
                on_keymap::<S>,
                (*bound).session,
                &raw const *alive,
            ),
            Registration::link_bare(
                &raw mut (*kb).events.modifiers,
                on_modifiers::<S>,
                (*bound).session,
                &raw const *alive,
            ),
        ];

        // Keyed by the base input-device pointer, exactly as `on_new_input`
        // keys a physical keyboard, so `on_input_destroy` recovers this entry
        // from the `events.destroy` data with no side channel.
        (*session).inputs.borrow_mut().insert(
            device as usize,
            InputDevice {
                alive,
                keyboard: Some(kb_nn),
                pointer: None,
                tablet: None,
                pad: None,
                touch: None,
                switch: None,
                _destroy: destroy,
                _listeners: listeners,
            },
        );

        update_seat_capabilities(runtime);

        // No borrow is held: the table insert above ended its borrow, so a
        // handler reaching back into the virtual-keyboard table on the event
        // cannot deadlock.
        {
            let deliver = (*session).deliver;
            (*session).dispatcher.emit(
                &*session,
                crate::dispatch::Event::VirtualKeyboardCreated(id),
                deliver,
            );
        }
    }
}

/// A client created a virtual pointer. Attach its embedded `wlr_pointer` to
/// the cursor exactly as a physical pointer from the backend would be, so the
/// seat gains pointer capability and its motion/button events mint input
/// serials. Teardown reuses [`on_input_destroy`], keyed by the pointer's base
/// input device, when the client destroys the virtual pointer.
unsafe extern "C" fn on_new_virtual_pointer<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked into
    // `wlr_virtual_pointer_manager_v1.events.new_virtual_pointer`, whose data
    // is a live `wlr_virtual_pointer_v1_new_pointer_event`. Its `new_pointer`
    // is a live `wlr_virtual_pointer_v1`; that pointer's embedded `pointer`
    // and that pointer's `base` input device are live and fully initialised
    // when wlroots announces it; the base's `events.destroy` fires when the
    // client destroys the virtual pointer, handled by `on_input_destroy`
    // under the same `device as usize` key inserted here.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let event = data.cast::<sys::wlr_virtual_pointer_v1_new_pointer_event>();
        // Null-checked before the first deref, matching the virtual
        // keyboard path: a null `data` or null `new_pointer` must miss
        // rather than trap.
        debug_assert!(
            !data.is_null(),
            "new_virtual_pointer emitted with null data"
        );
        let Some(event) = NonNull::new(event) else {
            return;
        };
        // SAFETY: `event` is live per the guard above; `new_pointer` is the
        // live virtual pointer the manager announced with it.
        let vp = (*event.as_ptr()).new_pointer;
        debug_assert!(
            !vp.is_null(),
            "new_virtual_pointer emitted with null new_pointer"
        );
        let Some(vp) = NonNull::new(vp) else {
            return;
        };
        let pointer = &raw mut (*vp.as_ptr()).pointer;
        let device = &raw mut (*vp.as_ptr()).pointer.base;
        let runtime = (*session).runtime;
        // As for a virtual keyboard.
        let id = runtime.record_virtual_pointer(vp);
        if runtime.is_session_locked() {
            ask_about_virtual_input(session, crate::VirtualDevice::Pointer(id));
        }

        // Single-seat assumption: the injected pointer is attached to this
        // runtime's only cursor, not routed by `(*event).suggested_seat` (the
        // seat the client suggested). Sound because this crate creates
        // exactly one seat, so the two are necessarily the same. A future
        // multi-seat crate must compare `(*event).suggested_seat` against the
        // target seat here instead of attaching unconditionally.

        let alive = Rc::new(Cell::new(true));
        let destroy = Registration::link_bare(
            &raw mut (*device).events.destroy,
            on_input_destroy::<S>,
            (*bound).session,
            &raw const *alive,
        );

        if let Some(cursor) = runtime.cursor_ptr() {
            sys::wlr_cursor_attach_input_device(cursor.as_ptr(), device);
        }
        let p_nn = NonNull::new_unchecked(pointer);
        runtime.record_pointer(p_nn);

        let listeners = vec![
            Registration::link_bare(
                &raw mut (*pointer).events.motion,
                on_pointer_motion::<S>,
                (*bound).session,
                &raw const *alive,
            ),
            Registration::link_bare(
                &raw mut (*pointer).events.motion_absolute,
                on_pointer_motion_absolute::<S>,
                (*bound).session,
                &raw const *alive,
            ),
            Registration::link_bare(
                &raw mut (*pointer).events.button,
                on_pointer_button::<S>,
                (*bound).session,
                &raw const *alive,
            ),
            Registration::link_bare(
                &raw mut (*pointer).events.axis,
                on_pointer_axis::<S>,
                (*bound).session,
                &raw const *alive,
            ),
        ];

        // Keyed by the base input-device pointer, exactly as `on_new_input`
        // keys a physical pointer, so `on_input_destroy` recovers this entry
        // from the `events.destroy` data with no side channel.
        (*session).inputs.borrow_mut().insert(
            device as usize,
            InputDevice {
                keyboard: None,
                pointer: Some(p_nn),
                tablet: None,
                pad: None,
                touch: None,
                switch: None,
                _destroy: destroy,
                _listeners: listeners,
                alive,
            },
        );

        update_seat_capabilities(runtime);

        // No borrow is held, for the reason the virtual keyboard path above
        // gives.
        {
            let deliver = (*session).deliver;
            (*session).dispatcher.emit(
                &*session,
                crate::dispatch::Event::VirtualPointerCreated(id),
                deliver,
            );
        }
    }
}

/// A client asked for a seat of its own. Record the pending request and
/// announce it, so the compositor can answer with
/// [`Runtime::ready_transient_seat`](crate::Runtime::ready_transient_seat)
/// or refuse with
/// [`Runtime::destroy_transient_seat`](crate::Runtime::destroy_transient_seat) —
/// an unanswered request leaves the client waiting.
///
/// Two listeners bound this request's lifetime. The per-request
/// resource-destroy listener (linked below into the request's own client
/// resource) evicts the runtime entry when the client goes away — an
/// ignored request, or a disconnect before the answer, must not leave a
/// dead entry naming freed memory, in this run or after it — and the
/// manager-destroy listener (linked
/// once per run in `register_toplevel_and_input`) clears whatever is still
/// pending when the manager itself dies. A transient seat exposes no public
/// destroy signal of its own, so without these two there would be nothing
/// to link into; FIX-3's listener-address recovery has no per-object signal
/// to recover from here, and needs none: creation carries the object in
/// `data`, and every end of the tracking (answer, resource death, manager
/// death) evicts by key.
unsafe extern "C" fn on_new_transient_seat<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked into `wlr_transient_seat_manager_v1.events.create_seat`,
    // whose data is a live `wlr_transient_seat_v1` — the manager passes the
    // request object, and the compositor's answer (`ready`/`deny`) is what
    // ends its life.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let ts = data.cast::<sys::wlr_transient_seat_v1>();
        debug_assert!(!data.is_null(), "create_seat emitted with null data");
        let Some(raw) = NonNull::new(ts) else {
            return;
        };
        // SAFETY: `raw` is the live request just announced; `resource` is
        // its inline client resource, borrowed here without retaining it.
        let resource = (*raw.as_ptr()).resource;
        debug_assert!(
            !resource.is_null(),
            "transient seat created with null resource"
        );
        // A null resource (never observed — wlroots always binds one)
        // leaves the request without a death watch, and an unwatched entry
        // would name freed memory on disconnect — so do not record what
        // cannot be watched: miss before recording anything.
        let Some(resource) = NonNull::new(resource) else {
            return;
        };
        // SAFETY: the resource is the live request's, and the runtime's own
        // table, which goes with it, holds the registration.
        let watch = Registration::link_transient_seat(resource, Rc::as_ptr(&runtime.inner), raw);
        let id = runtime.record_transient_seat(raw, Some(watch));
        // Copy out, drop every borrow, then emit: a handler that answers the
        // request on the event (consuming the entry just recorded) must not
        // deadlock on a still-held borrow — and no borrow crosses the emit.
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            crate::dispatch::Event::TransientSeatRequested(id),
            deliver,
        );
    }
}

/// A pending transient-seat request's client resource is going away: the
/// client disconnected, or destroyed it. Evict the request, which drops this
/// very listener with it. An answered one is not watched any more.
///
/// Not generic over the handlers, as it belongs to the runtime and not to a
/// run: see [`Registration::link_transient_seat`].
unsafe extern "C" fn on_transient_seat_resource_destroy(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `link_transient_seat`, whose `session` is the runtime
    // that holds this registration, and so is live. The request comes from the
    // bound slot, as the data is the resource. Unlinking the firing listener is
    // sound: libwayland's walk has moved past it.
    unsafe {
        let bound = bound_of(l);
        let BoundKind::TransientSeat(ts) = (*bound).kind else {
            return;
        };
        let runtime = &*(*bound).session.cast::<crate::runtime::RuntimeInner>();
        runtime.forget_transient_seat(ts.as_ptr() as usize);
    }
}

/// The transient-seat manager is going away. Clear whatever requests are
/// still pending: the manager's death takes its objects with it, so any
/// entry naming one would dangle. No event is announced — the manager's own
/// teardown is display teardown, and every pending request simply ceases
/// to be answerable.
unsafe extern "C" fn on_transient_seat_manager_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `register_toplevel_and_input` into the transient
    // seat manager's own `events.destroy`; the manager is still live memory
    // for this emission. Nothing is read through it — clearing the table
    // only drops borrowed pointers, never dereferences them.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        (*session).runtime.clear_transient_seats();
    }
}

/// The virtual-keyboard manager is going away. Clear whatever virtual
/// keyboards are still tracked: the manager's death takes its objects with
/// it, so any entry naming one would dangle. No event is announced — the
/// manager's own teardown is display teardown, and every tracked keyboard
/// simply ceases to resolve.
///
/// No double-evict with the device-destroy sweep: that path evicts by
/// embedded keyboard (`retain`), which misses harmlessly on an already
/// cleared table.
unsafe extern "C" fn on_virtual_keyboard_manager_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `register_toplevel_and_input` into the virtual
    // keyboard manager's own `events.destroy`; the manager is still live
    // memory for this emission. Nothing is read through it — clearing the
    // table only drops borrowed pointers, never dereferences them.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        runtime.inner.virtual_keyboards.borrow_mut().clear();
    }
}

/// The virtual-pointer manager is going away. Clear whatever virtual
/// pointers are still tracked, for the reason
/// [`on_virtual_keyboard_manager_destroy`] gives. No event is announced.
///
/// No double-evict with the device-destroy sweep, for the same reason:
/// that path evicts by embedded pointer (`retain`), which misses
/// harmlessly on an already cleared table.
unsafe extern "C" fn on_virtual_pointer_manager_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `register_toplevel_and_input` into the virtual
    // pointer manager's own `events.destroy`; the manager is still live
    // memory for this emission. Nothing is read through it — clearing the
    // table only drops borrowed pointers, never dereferences them.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        runtime.inner.virtual_pointers.borrow_mut().clear();
    }
}

/// The shortcuts-inhibit manager is going away. Clear whatever inhibitors
/// are still tracked, for the reason
/// [`on_virtual_keyboard_manager_destroy`] gives. No event is announced.
///
/// No double-evict with the per-inhibitor destroy path: that path evicts
/// by id (`HashMap::remove`), which misses harmlessly on an already
/// cleared table.
unsafe extern "C" fn on_shortcuts_inhibit_manager_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `register_toplevel_and_input` into the
    // shortcuts-inhibit manager's own `events.destroy`; the manager is
    // still live memory for this emission. Nothing is read through it —
    // clearing the table only drops borrowed pointers, never dereferences
    // them.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        runtime.inner.shortcuts_inhibitors.borrow_mut().clear();
    }
}

/// The seat is going away. Evict the tracked cursor and reset its
/// mapping/image tracking, for the reason
/// [`on_virtual_keyboard_manager_destroy`] gives: the cursor was created
/// with the seat and dies with it, and a `wlr_cursor` exposes no public
/// per-object destroy signal of its own. No event is announced.
///
/// After this [`Runtime::cursor_id`], [`Runtime::cursor_state`] and
/// [`Runtime::try_cursor`] miss again, exactly as before the seat existed.
unsafe extern "C" fn on_seat_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `register_toplevel_and_input` into the seat's own
    // `events.destroy`; the seat is still live memory for this emission.
    // Nothing is read through it — `forget_cursor` only drops borrowed
    // pointers and resets tracking cells, never dereferences them.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        runtime.forget_cursor();
    }
}

/// A new input device was announced. Give a keyboard a keymap and hook it to
/// the seat, attach a pointer to the cursor, and recompute the seat's
/// capabilities either way.
unsafe extern "C" fn on_new_input<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `Backend::register_toplevel_and_input` into
    // `wlr_backend.events.new_input`, whose data is a live `wlr_input_device`
    // — live and fully initialised, including its own `events.destroy`, at
    // the point wlroots announces it. The device outlives this call; the
    // listeners linked below outlive it too, up to the device's own destroy
    // (watched via `InputDevice::_destroy`) or the end of this run,
    // whichever comes first.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let device = data.cast::<sys::wlr_input_device>();
        let runtime = (*session).runtime;

        let alive = Rc::new(Cell::new(true));
        // Registered before anything else on this device, mirroring
        // `Backend::autocreate`'s own death watch — and, unlike that one,
        // this is load-bearing for more than the flag: see `InputDevice`'s
        // own doc for why `on_input_destroy` (not `on_owner_destroy`,
        // which this device-watch reused before this was found unsound)
        // must unlink this device's other listeners synchronously, from
        // inside the very emission this registers for.
        let destroy = Registration::link_bare(
            &raw mut (*device).events.destroy,
            on_input_destroy::<S>,
            (*bound).session,
            &raw const *alive,
        );

        let mut listeners = Vec::new();
        let mut keyboard = None;
        let mut pointer = None;
        let mut tablet = None;
        let mut pad = None;
        let mut touch = None;
        let mut switch = None;

        match (*device).type_ {
            sys::wlr_input_device_type::WLR_INPUT_DEVICE_KEYBOARD => {
                let kb = sys::wlr_keyboard_from_input_device(device);
                if !kb.is_null() {
                    // A default keymap from the environment (XKB_DEFAULT_LAYOUT
                    // and friends), because a keyboard with no keymap produces
                    // no keysyms at all and the symptom is silence.
                    let ctx = xkbcommon_sys::xkb_context_new(xkbcommon_sys::XKB_CONTEXT_NO_FLAGS);
                    if !ctx.is_null() {
                        let keymap = xkbcommon_sys::xkb_keymap_new_from_names(
                            ctx,
                            std::ptr::null(),
                            xkbcommon_sys::XKB_KEYMAP_COMPILE_NO_FLAGS,
                        );
                        if !keymap.is_null() {
                            sys::wlr_keyboard_set_keymap(kb, keymap);
                            xkbcommon_sys::xkb_keymap_unref(keymap);
                        }
                        xkbcommon_sys::xkb_context_unref(ctx);
                    }
                    sys::wlr_keyboard_set_repeat_info(kb, 25, 600);

                    let kb_nn = NonNull::new_unchecked(kb);
                    // One of an earlier run may have been there, whose going
                    // nobody heard of.
                    runtime.forget_virtual_keyboards_for_keyboard(kb_nn);
                    runtime.share_keymap(kb_nn);
                    runtime.record_keyboard(kb_nn);
                    runtime.adopt_locks(kb_nn);
                    runtime.begin_keyboard(kb_nn);
                    keyboard = Some(kb_nn);

                    listeners.push(Registration::link(
                        &raw mut (*kb).events.key,
                        on_key::<S>,
                        (*bound).session,
                        &raw const *alive,
                        std::ptr::null(),
                        BoundKind::Keyboard(kb_nn),
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*kb).events.keymap,
                        on_keymap::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*kb).events.modifiers,
                        on_modifiers::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                }
            }
            sys::wlr_input_device_type::WLR_INPUT_DEVICE_POINTER => {
                if let Some(cursor) = runtime.cursor_ptr() {
                    sys::wlr_cursor_attach_input_device(cursor.as_ptr(), device);
                }
                let raw_pointer = sys::wlr_pointer_from_input_device(device);
                if !raw_pointer.is_null() {
                    let p_nn = NonNull::new_unchecked(raw_pointer);
                    // As for a keyboard.
                    runtime.forget_virtual_pointers_for_pointer(p_nn);
                    runtime.record_pointer(p_nn);
                    pointer = Some(p_nn);

                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.motion,
                        on_pointer_motion::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.motion_absolute,
                        on_pointer_motion_absolute::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.button,
                        on_pointer_button::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.axis,
                        on_pointer_axis::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.swipe_begin,
                        on_pointer_swipe_begin::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.swipe_update,
                        on_pointer_swipe_update::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.swipe_end,
                        on_pointer_swipe_end::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.pinch_begin,
                        on_pointer_pinch_begin::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.pinch_update,
                        on_pointer_pinch_update::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.pinch_end,
                        on_pointer_pinch_end::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.hold_begin,
                        on_pointer_hold_begin::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_pointer).events.hold_end,
                        on_pointer_hold_end::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                }
            }
            sys::wlr_input_device_type::WLR_INPUT_DEVICE_TABLET => {
                let tab = sys::wlr_tablet_from_input_device(device);
                if !tab.is_null() {
                    // A tablet moves the cursor exactly like a pointer —
                    // attach it so the cursor follows the pen without the
                    // compositor repeating the pointer arm's call.
                    if let Some(cursor) = runtime.cursor_ptr() {
                        // SAFETY: `device` is the live input device just
                        // announced, and `cursor` is this runtime's own live
                        // cursor; attaching only records the device, which
                        // `on_input_destroy` detaches by dropping this entry.
                        sys::wlr_cursor_attach_input_device(cursor.as_ptr(), device);
                    }
                    // SAFETY: `tab` is non-null per the check above and live
                    // for as long as `device` is — the same lifetime the
                    // keyboard/pointer arms rely on for their own listeners.
                    let tab_nn = NonNull::new_unchecked(tab);
                    tablet = Some(tab_nn);
                    listeners.push(Registration::link_bare(
                        &raw mut (*tab).events.axis,
                        on_tablet_tool_axis::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*tab).events.proximity,
                        on_tablet_tool_proximity::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*tab).events.tip,
                        on_tablet_tool_tip::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*tab).events.button,
                        on_tablet_tool_button::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                }
            }
            sys::wlr_input_device_type::WLR_INPUT_DEVICE_TABLET_PAD => {
                let pad_raw = sys::wlr_tablet_pad_from_input_device(device);
                if !pad_raw.is_null() {
                    // SAFETY: `device` is non-null by the wlroots signal
                    // contract — the first derefs already happened upstream
                    // (the `events.destroy` link above and the `type_` match
                    // scrutinee), so a null device would have trapped long
                    // before this arm.
                    let device_nn = NonNull::new_unchecked(device);
                    // SAFETY: `pad_raw` is non-null per the check above and
                    // live for as long as `device` is — the same lifetime
                    // the keyboard/pointer arms rely on.
                    let pad_nn = NonNull::new_unchecked(pad_raw);
                    pad = Some(pad_nn);
                    // Records unconditionally; creates the v2 pad for
                    // clients when manager and seat exist (best-effort —
                    // managers precede input in every real setup, and the
                    // id resolves either way).
                    runtime.ensure_tablet_pad(device_nn, pad_nn);
                    listeners.push(Registration::link_tablet_pad(
                        &raw mut (*pad_raw).events.button,
                        on_tablet_pad_button::<S>,
                        (*bound).session,
                        &raw const *alive,
                        pad_nn,
                    ));
                    listeners.push(Registration::link_tablet_pad(
                        &raw mut (*pad_raw).events.ring,
                        on_tablet_pad_ring::<S>,
                        (*bound).session,
                        &raw const *alive,
                        pad_nn,
                    ));
                    listeners.push(Registration::link_tablet_pad(
                        &raw mut (*pad_raw).events.strip,
                        on_tablet_pad_strip::<S>,
                        (*bound).session,
                        &raw const *alive,
                        pad_nn,
                    ));
                }
            }
            sys::wlr_input_device_type::WLR_INPUT_DEVICE_TOUCH => {
                // A touch moves the cursor exactly like a pointer — attach
                // it so the cursor follows the finger without the
                // compositor repeating the pointer arm's call.
                if let Some(cursor) = runtime.cursor_ptr() {
                    // SAFETY: `device` is the live input device just
                    // announced, and `cursor` is this runtime's own live
                    // cursor; attaching only records the device, which
                    // `on_input_destroy` detaches by dropping this entry.
                    sys::wlr_cursor_attach_input_device(cursor.as_ptr(), device);
                }
                let raw_touch = sys::wlr_touch_from_input_device(device);
                if !raw_touch.is_null() {
                    // SAFETY: `raw_touch` is non-null per the check above
                    // and live for as long as `device` is — the same
                    // lifetime the keyboard/pointer arms rely on for their
                    // own listeners.
                    let touch_nn = NonNull::new_unchecked(raw_touch);
                    runtime.record_touch(touch_nn);
                    touch = Some(touch_nn);

                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_touch).events.down,
                        on_touch_down::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_touch).events.up,
                        on_touch_up::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_touch).events.motion,
                        on_touch_motion::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_touch).events.cancel,
                        on_touch_cancel::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                    listeners.push(Registration::link_bare(
                        &raw mut (*raw_touch).events.frame,
                        on_touch_frame::<S>,
                        (*bound).session,
                        &raw const *alive,
                    ));
                }
            }
            sys::wlr_input_device_type::WLR_INPUT_DEVICE_SWITCH => {
                let raw_switch = sys::wlr_switch_from_input_device(device);
                if !raw_switch.is_null() {
                    // SAFETY: `raw_switch` is non-null per the check above
                    // and live for as long as `device` is — the same
                    // lifetime the keyboard/pointer arms rely on.
                    let switch_nn = NonNull::new_unchecked(raw_switch);
                    runtime.record_switch(switch_nn);
                    switch = Some(switch_nn);

                    // The toggle event names no device (only time, type and
                    // state), so identity rides the listener slot
                    // (`link_switch`), on the same FIX-3 terms as the pad
                    // listeners above.
                    listeners.push(Registration::link_switch(
                        &raw mut (*raw_switch).events.toggle,
                        on_switch_toggle::<S>,
                        (*bound).session,
                        &raw const *alive,
                        switch_nn,
                    ));
                }
            }
            _ => {}
        }

        // Keyed by the device pointer's own address, which is exactly the
        // `data` `on_input_destroy` receives (`wlr_input_device_finish`
        // emits `events.destroy` with `wlr_device` itself as data — the
        // same pointer this signal was linked against), so that callback
        // recovers this same key with no side channel needed.
        (*session).inputs.borrow_mut().insert(
            device as usize,
            InputDevice {
                alive,
                keyboard,
                pointer,
                tablet,
                pad,
                touch,
                switch,
                _destroy: destroy,
                _listeners: listeners,
            },
        );

        // Capabilities are recomputed rather than accumulated: a seat that
        // advertises a keyboard or pointer it does not have makes clients
        // wait for input that never arrives.
        update_seat_capabilities(runtime);
    }
}

/// A device is being removed — unplugged, or a VT switch's
/// `libinput_suspend` tearing every device down. Unlink every one of this
/// device's listeners **now**, synchronously, before returning: see
/// [`InputDevice`]'s own doc for why wlroots aborts the process if this
/// doesn't happen before this emission returns.
unsafe extern "C" fn on_input_destroy<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a device's own `events.destroy`.
    // `data` is the same `*mut wlr_input_device` `wlr_input_device_finish`
    // was called on — confirmed against wlroots 0.20's own
    // `types/wlr_input_device.c`, which emits with `wlr_device` itself as
    // the signal data — and so, cast to `usize`, recovers the exact key
    // `on_new_input` inserted this entry under. The device (and the
    // keyboard/pointer struct embedding it, if any) is still live memory at
    // this point: `wlr_input_device_finish`'s own asserts, which this
    // exists to satisfy, run *after* this emission returns, and freeing the
    // struct is the removing backend's job, done only after `*_finish`
    // itself returns.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        let key = data as usize;

        // Removed, not merely looked up: dropping the entry (below) unlinks
        // `_destroy` — this very listener, sound for the same reason
        // `on_toplevel_destroy` unlinking itself is (`wl_signal_emit_mutable`
        // has already advanced its cursor past the firing listener) — and
        // every listener in `_listeners`, all before this call returns.
        let removed = (*session).inputs.borrow_mut().remove(&key);
        if let Some(entry) = removed {
            keep_capabilities_of(runtime, &entry);
            if let Some(kb) = entry.keyboard {
                let modifiers = ModifierState::of(kb);
                let held = modifiers.depressed | modifiers.latched != 0;
                let held = held && !runtime.is_virtual_keyboard(kb);
                runtime.forget_keys_of(kb);
                runtime.forget_keyboard(kb);
                // The virtual keyboard's destroy path: it dies with its
                // device and exposes no public per-object destroy signal of
                // its own, so this sweep — not a listener — is what evicts
                // its tracking entry (the same backstop discipline the
                // tablet-tool table keeps below).
                runtime.forget_virtual_keyboards_for_keyboard(kb);
                // wlroots only takes this one from the seat, which would leave
                // it without a keyboard, and what is typed on others unheard.
                runtime.settle_seat_keyboard();
                if held {
                    runtime.repeat_modifiers();
                }
            }
            if let Some(p) = entry.pointer {
                runtime.forget_pointer(p);
                // As for virtual keyboards above: the virtual pointer dies
                // with its device, so this sweep is its destroy path.
                runtime.forget_virtual_pointers_for_pointer(p);
            }
            if let Some(tab) = entry.tablet {
                // Backstop for tools that never got their own destroy
                // emission: forget every address this tablet announced and
                // drop each tool's run-scoped destroy listener now. Sound —
                // the tools are still live: wlroots frees them only after
                // this emission returns, the same phase the keyboard/pointer
                // unlinks in `entry`'s own drop rely on.
                for tool in runtime.take_tablet_tools_for_tablet(tab) {
                    (*session)
                        .tablet_tools
                        .borrow_mut()
                        .remove(&(tool.as_ptr() as usize));
                }
            }
            if let Some(pad) = entry.pad {
                runtime.forget_tablet_pad(pad);
            }
            if let Some(touch) = entry.touch {
                runtime.forget_touch(touch);
            }
            if let Some(switch) = entry.switch {
                runtime.forget_switch(switch);
            }
            drop(entry);
        }

        update_seat_capabilities(runtime);
    }
}

/// A device goes. If the session is locked and a client brought it along, the seat
/// goes on saying that it has the like.
fn keep_capabilities_of(runtime: &Runtime, device: &InputDevice) {
    if !runtime.is_session_locked() {
        return;
    }
    let mut kept = runtime.inner.kept_capabilities.get();
    let of_client = |kb: &NonNull<_>| runtime.is_virtual_keyboard(*kb);
    if device.keyboard.as_ref().is_some_and(of_client) && runtime.has_keyboard() {
        kept |= WL_SEAT_CAPABILITY_KEYBOARD;
    }
    let of_client = |pointer: &NonNull<_>| runtime.is_virtual_pointer(*pointer);
    if device.pointer.as_ref().is_some_and(of_client) && runtime.has_pointer() {
        kept |= WL_SEAT_CAPABILITY_POINTER;
    }
    runtime.inner.kept_capabilities.set(kept);
}

/// Ask the handler whether a virtual device counts while the session is locked.
/// Without an answer it does not.
///
/// # Safety
///
/// `session` must be this run's.
unsafe fn ask_about_virtual_input<S: Handlers>(
    session: *const Session<'_, S>,
    device: crate::VirtualDevice,
) {
    // SAFETY: the runtime outlives the session.
    unsafe {
        let runtime = (*session).runtime;
        let Some(input) = runtime.virtual_input(device) else {
            return;
        };
        let question = |state: &mut S| state.virtual_input_while_locked(&input);
        let answer = (*session)
            .dispatcher
            .ask(&*session, question, (*session).deliver);
        runtime.allow_virtual_input(device, answer.unwrap_or(false));
    }
}

/// Tell the handler that the virtual devices which do not count while the session
/// is locked have let go of what they had down. The clients and the seat know no
/// button or key of theirs any more, as the focus went from the desktop.
///
/// The handler knows that it is locked: what it does for a key that is let go of
/// would otherwise still be done to the desktop.
///
/// # Safety
///
/// `session` must be this run's.
unsafe fn let_go_of_refused_input<S: Handlers>(session: *const Session<'_, S>) {
    // SAFETY: the runtime outlives the session. The keyboards are live, and stay
    // so: only their clients end them. No borrow is held over the calls.
    unsafe {
        let runtime = (*session).runtime;
        let deliver = (*session).deliver;
        let (keys, buttons) = runtime.let_go_of_refused();
        for (kb, keycode) in keys {
            let event = Event::Key {
                queued: None,
                keycode,
                keysym: keysym_for_keycode(kb.as_ptr(), keycode),
                modifiers_raw: modifier_mask(kb, runtime.modifiers_of(kb)),
                pressed: false,
                time_msec: 0,
            };
            (*session).dispatcher.emit(&*session, event, deliver);
        }
        let position = runtime.cursor_ptr().map(|cursor| {
            let cursor = cursor.as_ptr();
            ((*cursor).x, (*cursor).y)
        });
        let (x, y) = position.unwrap_or_default();
        for button in buttons {
            let event = Event::PointerButton {
                x_milli: (x * 1000.0) as i64,
                y_milli: (y * 1000.0) as i64,
                button,
                pressed: false,
                time_msec: 0,
            };
            (*session).dispatcher.emit(&*session, event, deliver);
        }
    }
}

unsafe extern "C" fn on_key<S: Handlers>(l: *mut sys::wl_listener, data: *mut std::ffi::c_void) {
    // SAFETY: linked by `on_new_input` into a live keyboard's `events.key`,
    // whose data is a `wlr_keyboard_key_event`; the keyboard is live for the
    // duration of the emission.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_keyboard_key_event>();
        let BoundKind::Keyboard(source) = (*bound).kind else {
            return;
        };
        let runtime = (*session).runtime;
        let counts = runtime.keyboard_counts(source);
        let key = (source.as_ptr() as usize, (*ev).keycode);
        let pressed = (*ev).state == sys::wl_keyboard_key_state::WL_KEYBOARD_KEY_STATE_PRESSED;
        if !runtime.admit_key(key, pressed, counts) {
            return;
        }
        runtime.notify_seat_activity();
        // Before anything returns: a release that this misses costs the next press.
        let repeated = runtime.note_key(key, pressed);
        if runtime.is_past_grab(source, (*ev).keycode, pressed, repeated) {
            if !repeated {
                let modifiers = ModifierState::of(source);
                forward_key(runtime, key, pressed, (*ev).time_msec, modifiers, false);
            }
            return;
        }
        let keysym = keysym_for_keycode(source.as_ptr(), (*ev).keycode);
        let modifiers_raw = modifier_mask(source, runtime.modifiers_of(source));

        // From here on it has its place in the order in which keys are sent on,
        // whenever the handler gets to answer: now, or if another one is running
        // after that. See `key_queue`.
        // `wl_keyboard` has no second press of a key that is down.
        let queued = if repeated {
            None
        } else {
            runtime.queue_key(key, source, pressed, (*ev).time_msec)
        };
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::Key {
                queued,
                keycode: (*ev).keycode,
                keysym,
                modifiers_raw,
                pressed,
                time_msec: (*ev).time_msec,
            },
            deliver,
        );
        if pressed && !is_modifier(keysym) {
            runtime.spend_latches(source);
        }
    }
}

/// Have what gets the next key read it by the keyboard that `modifiers` are of, and
/// with those. Returns whether it was told of them, as that is another keyboard than
/// before.
///
/// Another keyboard with the same keymap is no news to a client: see
/// [`Runtime::share_keymap`].
///
/// # Safety
///
/// `seat` must be live, and `grab` if there is one.
unsafe fn read_keys_by(
    runtime: &Runtime,
    seat: NonNull<sys::wlr_seat>,
    grab: Option<NonNull<sys::wlr_input_method_keyboard_grab_v2>>,
    modifiers: ModifierState,
) -> bool {
    let Some(kb) = runtime.keyboard_at(modifiers.keyboard) else {
        return false;
    };
    // SAFETY: the caller's, and a keyboard that is there is live. Both tell of the
    // modifiers that it has now, which may be later ones.
    unsafe {
        let current = match grab {
            Some(grab) => (*grab.as_ptr()).keyboard,
            None => sys::wlr_seat_get_keyboard(seat.as_ptr()),
        };
        // The user's keyboards with the same keymap are as one, and it knows the modifiers.
        if runtime.alike(kb).iter().any(|it| it.as_ptr() == current) {
            return false;
        }
        let is_later = ModifierState::of(kb) != modifiers;
        let mut modifiers = modifiers.to_raw();
        match grab {
            Some(grab) => {
                let grab = grab.as_ptr();
                sys::wlr_input_method_keyboard_grab_v2_set_keyboard(grab, kb.as_ptr());
                if is_later {
                    let modifiers = &raw mut modifiers;
                    sys::wlr_input_method_keyboard_grab_v2_send_modifiers(grab, modifiers);
                }
            }
            None => {
                sys::wlr_seat_set_keyboard(seat.as_ptr(), kb.as_ptr());
                if is_later {
                    sys::wlr_seat_keyboard_notify_modifiers(seat.as_ptr(), &raw const modifiers);
                }
            }
        }
    }
    true
}

/// Send a key on. One that the handler `consumed` is only noted.
pub(crate) fn forward_key(
    runtime: &Runtime,
    key: crate::key_queue::Key,
    pressed: bool,
    time_msec: u32,
    modifiers: ModifierState,
    consumed: bool,
) {
    let grab = grab_for_key(runtime, key, pressed, consumed);
    let keycode = key.1;
    let Some(seat) = runtime.seat_ptr().filter(|_| !consumed) else {
        return;
    };
    let state = if pressed {
        sys::wl_keyboard_key_state::WL_KEYBOARD_KEY_STATE_PRESSED
    } else {
        sys::wl_keyboard_key_state::WL_KEYBOARD_KEY_STATE_RELEASED
    };
    // SAFETY: the seat is live, and so is the grab, whose destroy listener takes
    // it out of the runtime first. The focused surface is live or null.
    unsafe {
        let focused = (*seat.as_ptr()).keyboard_state.focused_surface;
        if pressed && !focused.is_null() {
            runtime.record_input_client(focused);
        }
        // It does not matter for a release.
        if pressed {
            read_keys_by(runtime, seat, grab, modifiers);
        }
        // The grab gets the key *instead of* the focused client.
        if let Some(grab) = grab {
            sys::wlr_input_method_keyboard_grab_v2_send_key(
                grab.as_ptr(),
                time_msec,
                keycode,
                state.0,
            );
        } else {
            sys::wlr_seat_keyboard_notify_key(seat.as_ptr(), time_msec, keycode, state.0);
        }
    }
}

/// Send modifiers on, to where [`forward_key`] sends the keys after them.
pub(crate) fn forward_modifiers(runtime: &Runtime, modifiers: ModifierState) {
    let Some(seat) = runtime.seat_ptr() else {
        return;
    };
    let source = runtime.keyboard_at(modifiers.keyboard);
    let is_own = source.is_some_and(|it| runtime.is_of_input_method(it));
    let grab = key_receiving_grab(runtime).filter(|_| !is_own && !is_grab_bypassed(runtime));
    // SAFETY: as in `forward_key`.
    unsafe {
        if read_keys_by(runtime, seat, grab, modifiers) {
            return;
        }
        let modifiers = modifiers.to_raw();
        if let Some(grab) = grab {
            sys::wlr_input_method_keyboard_grab_v2_send_modifiers(
                grab.as_ptr(),
                (&raw const modifiers).cast_mut(),
            );
        } else {
            sys::wlr_seat_keyboard_notify_modifiers(seat.as_ptr(), &raw const modifiers);
        }
    }
}

unsafe extern "C" fn on_keymap<S: Handlers>(l: *mut sys::wl_listener, data: *mut std::ffi::c_void) {
    // SAFETY: linked into a live keyboard's `events.keymap`, whose data is that, with
    // this `S`.
    unsafe {
        let session = (*bound_of(l)).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        if let Some(kb) = NonNull::new(data.cast::<sys::wlr_keyboard>()) {
            // This can be called again in here, for the same keymap.
            runtime.share_keymap(kb);
            runtime.adopt_locks(kb);
            // A virtual keyboard can be typed on from its first one on.
            if runtime.note_keymap(kb) {
                runtime.begin_keyboard(kb);
            }
        }
        runtime.check_keymap_of_held_keys();
    }
}

unsafe extern "C" fn on_modifiers<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live keyboard's
    // `events.modifiers`, whose data is that. No handler is called; this only
    // forwards state the focused client needs to interpret the keys it is
    // being sent.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let source = NonNull::new(data.cast::<sys::wlr_keyboard>());
        if source.is_some_and(|it| !(*session).runtime.keyboard_counts(it)) {
            return;
        }
        let Some(source) = source else {
            return;
        };
        let runtime = (*session).runtime;
        if runtime.is_sharing_locks() {
            // It is told of those of the other one.
            return;
        }
        runtime.share_locks(source);
        let modifiers = runtime.modifiers_of(source);
        if runtime.has_receiving_grab() && runtime.is_of_input_method(source) {
            // Those of the keys that are past it too, for which nothing waits.
            runtime.note_handed_back(source);
            forward_modifiers(runtime, modifiers);
        } else if runtime.hands_keys_back(source) && runtime.seat_keyboard() != Some(source) {
            // The grab is gone, and what is typed now comes from the user's keyboards, with
            // their modifiers. This is late.
        } else {
            runtime.queue_modifiers(modifiers);
        }
    }
}

/// Reconcile pointer-constraint activation with the surface that just gained
/// pointer focus. Called from the single pointer-focus chokepoint
/// ([`enter_surface_under_cursor`]) so activation tracks focus exactly.
///
/// First, if a constraint is active on a *different* surface than `focused`,
/// deactivate it: send its `deactivated` event and clear `active_constraint`.
/// When that constraint was a **lock** carrying an enabled cursor hint, warp
/// the cursor to the hint first — the client's requested resting place for the
/// pointer once the lock releases. (If the active constraint is already on
/// `focused`, nothing changes and no re-activation is attempted.)
///
/// Then, if `focused` has a stored constraint for this `seat`, activate it:
/// send its `activated` event and record it as `active_constraint`. This is
/// gated on [`Runtime::is_session_locked`] — while the session is locked the
/// lock surface owns focus and no client constraint may take the pointer, a
/// defensive guard on top of the focus routing that already keeps a normal
/// surface from being entered under a lock.
///
/// # Safety
///
/// `session` is this callback's own live `Session`; `focused` is a surface
/// from this runtime's scene or null; `seat` must be a live `wlr_seat`.
unsafe fn update_pointer_constraint_activation<S: Handlers>(
    session: *const Session<'_, S>,
    focused: *mut sys::wlr_surface,
    seat: *mut sys::wlr_seat,
) {
    // SAFETY: `session` is live per the contract; the constraints it references
    // are live for as long as they remain in the map (their destroy handler
    // removes them synchronously).
    unsafe {
        let runtime = (*session).runtime;

        // Deactivate the active constraint if focus moved off its surface.
        if let Some(active) = runtime.active_constraint() {
            if (*active.as_ptr()).surface == focused {
                // Same surface still focused — the active constraint stands.
                return;
            }
            // Locked with an enabled cursor hint: park the cursor at the hint
            // before releasing the lock.
            if (*active.as_ptr()).type_
                == sys::wlr_pointer_constraint_v1_type::WLR_POINTER_CONSTRAINT_V1_LOCKED
                && (*active.as_ptr()).current.cursor_hint.enabled
            {
                // The hint is in the surface's own coordinates.
                let hx = (*active.as_ptr()).current.cursor_hint.x;
                let hy = (*active.as_ptr()).current.cursor_hint.y;
                if let Some((x, y)) = runtime.surface_position((*active.as_ptr()).surface) {
                    runtime.warp_cursor(f64::from(x) + hx, f64::from(y) + hy);
                }
            }
            sys::wlr_pointer_constraint_v1_send_deactivated(active.as_ptr());
            runtime.inner.active_constraint.set(None);
        }

        // Do not activate onto no surface, nor while the session is locked.
        if focused.is_null() || runtime.is_session_locked() {
            return;
        }

        // Activate a constraint stored for `focused` on this seat, if any.
        let candidate = {
            let map = (*session).pointer_constraints.borrow();
            map.values()
                .map(|entry| entry.constraint)
                .find(|c| (*c.as_ptr()).surface == focused && (*c.as_ptr()).seat == seat)
        };
        if let Some(c) = candidate {
            sys::wlr_pointer_constraint_v1_send_activated(c.as_ptr());
            runtime.inner.active_constraint.set(Some(c));
        }
    }
}

/// Move the pointer focus and forward a motion to whatever the cursor is
/// over, or clear pointer focus if it is over nothing. Shared by
/// `on_pointer_motion`, `on_pointer_motion_absolute` and `on_pointer_button`
/// rather than factored differently: each caller already has the frame and
/// the cursor's current position in hand, and this only names the repeated
/// "find the surface under the cursor and enter/clear-focus it" step, not
/// the forwarding call itself (which differs per caller: motion sends a
/// motion, a button sends nothing here at all).
///
/// Routed through [`Runtime::leaf_surface_at`], **not**
/// [`Runtime::toplevel_at`]: the latter answers "which window, and where in
/// that window", and the window's root surface is not the surface that was
/// struck whenever the hit lands on a popup or a subsurface. Using it here
/// would notify the toplevel's root surface for a click that belongs to a
/// popup — which gets no input at all — and at a window-relative offset
/// rather than the struck surface's own. `leaf_surface_at` resolves the
/// actual struck surface, so this always notifies the right one.
///
/// All client forwards go through the frame — the relay handlers never touch
/// the raw notifies — and the frame, `finish` included, no-ops when the run
/// has no seat, so a seatless call moves no focus and activates nothing.
///
/// # Safety
///
/// `session` must be this callback's own live `Session`.
unsafe fn enter_surface_under_cursor<S: Handlers>(
    session: *const Session<'_, S>,
    frame: &PointerFrame,
    x: f64,
    y: f64,
    time_msec: u32,
) {
    // SAFETY: `session` is this callback's own live `Session`; `runtime`
    // outlives the call.
    let runtime = unsafe { (*session).runtime };
    let Some(seat) = frame.seat() else {
        return;
    };
    let seat = seat.as_ptr();
    let focused: *mut sys::wlr_surface = match runtime.leaf_surface_at(x, y) {
        // SAFETY: `leaf_surface_at` reads `surface` out of a live
        // `wlr_scene_surface` found in this runtime's own scene, which
        // outlives the call; the seat is the frame's captured live seat, and
        // `surface` is live per the hit test's contract, which `send_enter`
        // upholds.
        Some((surface, sx, sy)) => unsafe {
            // wlroots sends no motion to the point that the client was last told of, be it with
            // the enter just now or before the window moved along with the cursor. But X11 has
            // the cursor in one place on the screen, and gets it wrong without a motion. So it
            // goes there from the next point, too near to matter.
            let has_moved = runtime.inner.cursor_told_at.replace((x, y)) != (x, y);
            frame.send_enter(surface, sx, sy);
            let state = &raw const (*seat).pointer_state;
            #[cfg(wlr_has_xwayland)]
            let is_x11 = !sys::wlr_xwayland_surface_try_from_wlr_surface(surface).is_null();
            #[cfg(not(wlr_has_xwayland))]
            let is_x11 = false;
            if is_x11
                && has_moved
                && (*state).focused_surface == surface
                && ((*state).sx, (*state).sy) == (sx, sy)
            {
                frame.send_motion(time_msec, sx + 1.0 / 256.0, sy);
            }
            frame.send_motion(time_msec, sx, sy);
            surface
        },
        // SAFETY: as above.
        None => {
            frame.clear_focus();
            std::ptr::null_mut()
        }
    };
    // This is the single pointer-focus chokepoint, so pointer-constraint
    // activation tracks focus exactly: whatever surface (or nothing) the
    // cursor just entered is what a constraint may activate on.
    // SAFETY: `session`, `focused` (a surface from this runtime's scene or
    // null), and `seat` are all live for this call.
    unsafe { update_pointer_constraint_activation(session, focused, seat) };
}

/// Give the pointer's focus to what is under it, without it having moved.
///
/// # Safety
///
/// `session` must be a callback's own live `Session`.
unsafe fn refresh_pointer_focus<S: Handlers>(session: *const Session<'_, S>) {
    // SAFETY: `runtime` outlives the call; `leaf_surface_at` returns a live
    // surface of this runtime's own scene.
    unsafe {
        let runtime = (*session).runtime;
        let frame = PointerFrame::of(runtime);
        let (Some(seat), Some(_)) = (frame.seat(), runtime.cursor_ptr()) else {
            return;
        };
        let (x, y) = runtime.cursor_position();
        let Some((surface, sx, sy)) = runtime.leaf_surface_at(x, y) else {
            return;
        };
        frame.send_enter(surface, sx, sy);
        update_pointer_constraint_activation(session, surface, seat.as_ptr());
        frame.finish();
    }
}

/// How many pointer buttons the seat currently considers held.
///
/// Read *before* handing wlroots a button event, so a press sees 0 exactly
/// when it is the first of a chord and a release sees 1 exactly when it is
/// the last.
///
/// # Safety
///
/// `seat` must be a live `wlr_seat`.
unsafe fn pointer_button_count(seat: *mut sys::wlr_seat) -> usize {
    // SAFETY: `pointer_state` is an inline field of a live `wlr_seat`, so
    // the pointer is valid for the read; wlroots maintains `button_count`
    // itself.
    unsafe {
        let state: *const sys::wlr_seat_pointer_state = &raw const (*seat).pointer_state;
        (*state).button_count
    }
}

/// The surface the seat currently holds pointer focus on, or null.
///
/// # Safety
///
/// `seat` must be a live `wlr_seat`.
unsafe fn pointer_focused_surface(seat: *mut sys::wlr_seat) -> *mut sys::wlr_surface {
    // SAFETY: as `pointer_button_count`. wlroots nulls this field itself
    // when the focused surface is destroyed, which is what makes comparing
    // a stored grab against it a safe liveness check.
    unsafe {
        let state: *const sys::wlr_seat_pointer_state = &raw const (*seat).pointer_state;
        (*state).focused_surface
    }
}

/// What a button event means for the implicit grab, decided purely from
/// whether it is a press and how many buttons were held *before* it.
///
/// Split out as a pure function because it is the whole of the grab's state
/// machine, and the alternative — inline `if pressed && count == 0` chains
/// inside an `extern "C"` frame — is exactly the shape that cannot be unit
/// tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonAction {
    /// The first button of a chord went down: take the grab.
    Begin,
    /// A button changed while others stay held: the grab is unaffected.
    Hold,
    /// The last held button came up: release the grab.
    End,
}

/// Classify a button event. `held_before` is [`pointer_button_count`] read
/// before wlroots is told about the event.
fn button_action(pressed: bool, held_before: usize) -> ButtonAction {
    match (pressed, held_before) {
        (true, 0) => ButtonAction::Begin,
        (true, _) => ButtonAction::Hold,
        // A release with at most one button outstanding ends the grab. The
        // `0` case cannot arise from a well-behaved device, but a release
        // wlroots never saw a press for must not be classified as `Hold`,
        // which would wedge a grab that nothing would ever clear.
        (false, 0 | 1) => ButtonAction::End,
        (false, _) => ButtonAction::Hold,
    }
}

/// Whether a recorded implicit grab still governs pointer delivery.
///
/// Pure, and the other half of the grab's state machine. Three ways it stops
/// applying, and the first is the subtle one:
///
/// * `dragging` — a drag-and-drop took the pointer while the button was
///   down. wlroots owns routing from then on, and the implicit grab must be
///   *dropped*, not merely bypassed: a drag that ends mid-chord frees its
///   surface, and a later allocation can hand the same address back. Keeping
///   the record around would leave that recycled address able to compare equal
///   to a surface the user never pressed. (wlroots 0.20.3 takes the focus away
///   as a drag starts and gives it to nothing until the end, so `focus_matches`
///   is false as well then. It is not promised.) A popup grab is another matter:
///   it says which client gets the pointer, and the pressed surface keeps it.
/// * `held == 0` — no button is down, so there is nothing to grab for.
///   Cannot normally arise (the release clears the grab), but a release
///   wlroots never saw would otherwise wedge one.
/// * `!focus_matches` — the seat's focus is null (wlroots nulls it when the
///   focused surface is destroyed) or has moved elsewhere. Either way the
///   record no longer describes reality.
fn grab_still_applies(dragging: bool, held: usize, focus_matches: bool) -> bool {
    !dragging && held > 0 && focus_matches
}

/// Whether a drag has the pointer: some grab does, and it is not the popups'.
///
/// # Safety
///
/// `seat` must be `runtime`'s live `wlr_seat`.
unsafe fn is_dragging(runtime: &Runtime, seat: *mut sys::wlr_seat) -> bool {
    // SAFETY: `seat` is live per this function's contract.
    unsafe { sys::wlr_seat_pointer_has_grab(seat) && !runtime.popups_have_pointer() }
}

/// The implicit grab, if it still governs pointer delivery. One that does not
/// is dropped, never merely skipped: see [`grab_still_applies`].
///
/// # Safety
///
/// `seat` must be `runtime`'s live `wlr_seat`.
unsafe fn grab_in_force(runtime: &Runtime, seat: *mut sys::wlr_seat) -> Option<PointerGrab> {
    let grab = runtime.pointer_grab()?;
    // SAFETY: `seat` is live per this function's contract.
    let (dragging, held, focused) = unsafe {
        (
            is_dragging(runtime, seat),
            pointer_button_count(seat),
            pointer_focused_surface(seat),
        )
    };
    // A menu that was opened by the press may have closed under the pointer. The
    // button is still for the others then: another menu, or the one it was on.
    let focus_matches = if focused.is_null() {
        grab.opened_for.is_some() && grab.opened_for == runtime.client_of_popups_with_pointer()
    } else {
        focused == grab.surface
    };
    if grab_still_applies(dragging, held, focus_matches) {
        return Some(grab);
    }
    runtime.set_pointer_grab(None);
    None
}

/// Record the implicit grab for the press that just landed, reading the
/// surface and surface-local coordinates back off the seat.
///
/// Deliberately reads the seat rather than taking the values
/// [`enter_surface_under_cursor`] computed: whether the enter actually took
/// effect is wlroots' decision (an explicit grab can refuse it), and the
/// seat is where that decision is recorded.
///
/// # Safety
///
/// `seat` must be a live `wlr_seat`, and the enter for this press must
/// already have been notified.
unsafe fn record_pointer_grab(runtime: &Runtime, seat: *mut sys::wlr_seat, x: f64, y: f64) {
    // SAFETY: `seat` is live per this function's contract.
    let (surface, sx, sy) = unsafe {
        let state: *const sys::wlr_seat_pointer_state = &raw const (*seat).pointer_state;
        ((*state).focused_surface, (*state).sx, (*state).sy)
    };
    // A press over nothing grabs nothing: there is no surface to keep
    // delivering to, and the ordinary re-focus path stays in charge.
    if surface.is_null() {
        runtime.set_pointer_grab(None);
        return;
    }
    runtime.set_pointer_grab(Some(PointerGrab {
        surface,
        ref_lx: x,
        ref_ly: y,
        ref_sx: sx,
        ref_sy: sy,
        opened_for: None,
    }));
}

/// Hand the implicit grab on to what is under the cursor, if the press opened a
/// popup: with a menu that opens on a press, the user goes on to an item with the
/// button held, and lets go there. Returns the grab as it is after that.
///
/// It goes to surfaces of the client only that has the popups, back to the one
/// that was pressed as well. Over anything else the last one keeps it, so that it
/// hears of the release. A slider in a popup keeps it all the time, as no popup
/// came since that was pressed.
///
/// GTK's menus take no part in it without the enter: nothing in one lights up, and
/// the release does nothing.
///
/// # Safety
///
/// `session` must be this callback's own live `Session`, `seat` its live seat and
/// `grab` in force: see [`grab_in_force`].
unsafe fn follow_into_popup<S: Handlers>(
    session: *const Session<'_, S>,
    frame: &PointerFrame,
    seat: *mut sys::wlr_seat,
    grab: PointerGrab,
    x: f64,
    y: f64,
) -> PointerGrab {
    // SAFETY: `session` is live per this function's contract.
    let runtime = unsafe { (*session).runtime };
    let Some(client) = grab.opened_for else {
        return grab;
    };
    if runtime.client_of_popups_with_pointer() != Some(client) {
        return grab;
    }
    let Some((surface, sx, sy)) = runtime.leaf_surface_at(x, y) else {
        return grab;
    };
    // SAFETY: the hit test returns a live surface, and `seat` is live.
    unsafe {
        if surface == pointer_focused_surface(seat) || Runtime::surface_client(surface) != client {
            return grab;
        }
        frame.send_enter_with_buttons(surface, sx, sy);
        update_pointer_constraint_activation(session, surface, seat);
    }
    let grab = PointerGrab {
        surface,
        ref_lx: x,
        ref_ly: y,
        ref_sx: sx,
        ref_sy: sy,
        ..grab
    };
    runtime.set_pointer_grab(Some(grab));
    grab
}

/// Deliver a motion for a cursor now at layout `(x, y)`: to the surface
/// holding the implicit grab if one is in force, and otherwise to whatever
/// the cursor is over, re-focusing as it goes.
///
/// This is the one place the implicit grab diverges from the pre-0.20.27
/// behaviour, and the divergence is narrow by design:
///
/// * A drag-and-drop keeps the old path verbatim. It *needs* the enter —
///   that is how the drag focus moves to the surface being dragged over.
/// * An xdg-popup grab keeps it while no button is held, and routes the enter
///   itself: only surfaces of the popup's client get one.
/// * With a button held and no drag, the pressed surface keeps
///   pointer focus and receives motion at coordinates derived from the
///   cursor delta. No `enter`, no `leave`, and so no re-evaluation of
///   pointer-constraint activation either — which is correct, because
///   activation follows the focused surface and the focused surface is
///   exactly what does not change here.
/// * Unless the press opened a popup: see [`follow_into_popup`].
/// * If the grab no longer applies — the surface was destroyed (wlroots
///   nulls the seat's focus) or focus moved out from under it — the grab is
///   dropped and the ordinary path runs.
///
/// # Safety
///
/// `session` must be this callback's own live `Session`.
unsafe fn pointer_motion_to_focus<S: Handlers>(
    session: *const Session<'_, S>,
    frame: &PointerFrame,
    x: f64,
    y: f64,
    time_msec: u32,
) {
    // SAFETY: `session` is live per this function's contract; `runtime`
    // outlives the call.
    let runtime = unsafe { (*session).runtime };
    let Some(seat) = frame.seat() else {
        return;
    };
    // SAFETY: `seat` is the frame's captured live seat.
    if let Some(grab) = unsafe { grab_in_force(runtime, seat.as_ptr()) } {
        // SAFETY: as above, and the grab is in force.
        let grab = unsafe { follow_into_popup(session, frame, seat.as_ptr(), grab, x, y) };
        let (sx, sy) = grab.surface_coords(x, y);
        frame.send_motion(time_msec, sx, sy);
        return;
    }
    // SAFETY: as above.
    unsafe { enter_surface_under_cursor(session, frame, x, y, time_msec) };
}

/// Forward raw motion deltas to relative-pointer clients, then announce
/// them (`Event::RelativeMotion`) — the shared tail of both motion relays.
///
/// `dx`/`dy` are the accelerated deltas the forward carries as the motion;
/// `udx`/`udy` the unaccelerated ones it carries alongside and the event
/// announces. The absolute relay has no separate unaccelerated delta, so it
/// passes the same pair twice.
///
/// Non-finite deltas are dropped before either the forward or the
/// milli-quantizing below: an `as i64` cast saturates infinities to the
/// extremes and maps `NaN` to zero, so without this a corrupt device delta
/// would announce a wild jump (and forward one to clients). The check runs
/// post-scale: `udx * 1000.0` can overflow to infinity for huge-but-finite
/// input (e.g. `1e300`), which would saturate the cast the same way — the
/// pre-scale value is finite, so only the scaled one catches it. Finiteness
/// alone still lets huge-but-finite values through (`1e300 * 1000.0` is
/// `1e303`, finite, yet far past `i64::MAX`), so a second guard drops scaled
/// magnitudes outside the `i64` range before the cast below.
///
/// A missing seat skips both — the forward has nowhere to go, and the event
/// would name motion no client saw.
///
/// # Safety
///
/// `session` must be this callback's own live `Session`.
unsafe fn emit_relative_motion<S: Handlers>(
    session: *const Session<'_, S>,
    time_msec: u32,
    dx: f64,
    dy: f64,
    udx: f64,
    udy: f64,
) {
    // Post-scale, so a huge-but-finite delta whose milli-scaling overflows
    // to infinity drops here rather than saturating the cast below. This
    // subsumes the pre-scale check for the unaccelerated pair (`NaN` and
    // infinity stay non-finite through the scaling); `dx`/`dy` travel
    // unscaled to the forward, so they are still checked raw.
    let (udx_milli, udy_milli) = (udx * 1000.0, udy * 1000.0);
    if !dx.is_finite() || !dy.is_finite() || !udx_milli.is_finite() || !udy_milli.is_finite() {
        return;
    }
    // SAFETY-adjacent but safe: a pure range check, no dereference. Huge-
    // yet-finite scaled deltas survive the finiteness gate above while still
    // saturating the `as i64` cast below into a wild jump, so drop them here
    // — before either the forward or the announce, on the same terms. The
    // comparison is `>=`, not `>`: `i64::MAX as f64` rounds up to exactly
    // 2^63, so `>` would let precisely that magnitude through to the
    // saturating cast.
    if udx_milli.abs() >= i64::MAX as f64 || udy_milli.abs() >= i64::MAX as f64 {
        return;
    }
    // SAFETY: `session` is live per this function's contract; `runtime`
    // outlives the call.
    unsafe {
        let runtime = (*session).runtime;
        let Some(seat) = runtime.seat_ptr() else {
            return;
        };
        // SAFETY: `seat` is this runtime's own live seat; the scalars are
        // plain values. The table borrow ended inside `seat_ptr`, so no
        // borrow crosses this emit.
        runtime.send_relative_pointer_motion(seat.as_ptr(), time_msec, dx, dy, udx, udy);
        // The forward settled; announce the raw device deltas to the
        // compositor too. Unaccelerated, matching what the clients got.
        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::RelativeMotion {
                dx_milli: udx_milli as i64,
                dy_milli: udy_milli as i64,
                time_msec,
            },
            deliver,
        );
    }
}

unsafe extern "C" fn on_pointer_motion<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's `events.motion`,
    // whose data is a `wlr_pointer_motion_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_motion_event>();
        let runtime = (*session).runtime;
        if !runtime.pointer_counts((*ev).pointer) {
            return;
        }
        runtime.notify_seat_activity();
        let Some(cursor) = runtime.cursor_ptr() else {
            return;
        };

        let device = &raw mut (*(*ev).pointer).base;
        let (dx, dy) = ((*ev).delta_x, (*ev).delta_y);
        let (udx, udy) = ((*ev).unaccel_dx, (*ev).unaccel_dy);
        let time_msec = (*ev).time_msec;

        // The frame every seat forward below goes through — the relay
        // handlers never touch the raw notifies.
        let frame = PointerFrame::of(runtime);

        // Pointer-constraint enforcement, applied to the *absolute* cursor
        // motion before it is committed. A relative-pointer client still gets
        // the raw deltas afterward, constraint or not.
        let active = runtime.active_constraint();
        let locked = matches!(active, Some(c)
            if (*c.as_ptr()).type_
                == sys::wlr_pointer_constraint_v1_type::WLR_POINTER_CONSTRAINT_V1_LOCKED);
        match active {
            // LOCKED: the cursor is frozen. Do not move it at all — skip the
            // `wlr_cursor_move` entirely — but still emit relative motion below
            // (a locked pointer is exactly what a relative-pointer client wants).
            Some(_) if locked => {}
            // CONFINED: clamp the intended motion into the region.
            Some(c) => {
                let region = &raw const (*c.as_ptr()).region;
                let (cx0, cy0) = ((*cursor.as_ptr()).x, (*cursor.as_ptr()).y);
                let (nx, ny) = (cx0 + dx, cy0 + dy);
                match runtime.confine_motion(region, cx0, cy0, nx, ny) {
                    // Old position was inside the region: warp to the confined
                    // point (never `wlr_cursor_move`, which would ignore the
                    // clamp).
                    Some((cxc, cyc)) => runtime.warp_cursor(cxc, cyc),
                    // Old position outside the region — `confine` returned
                    // `false` and left its out-params untouched. Re-anchor the
                    // cursor into the region rather than "keeping it put",
                    // which would wedge every future motion (a client can force
                    // this via `set_region`; the set-region handler re-anchors
                    // too, making this arm belt-and-suspenders).
                    None => {
                        runtime.reanchor_cursor_into_region(c);
                    }
                }
            }
            // Unconstrained: the ordinary path.
            None => {
                if let Some(cursor) = runtime.placed_cursor_ptr() {
                    sys::wlr_cursor_move(cursor.as_ptr(), device, dx, dy);
                }
            }
        }

        // Always, on every motion regardless of constraint: forward the raw
        // deltas to relative-pointer clients and announce them.
        emit_relative_motion(session, time_msec, dx, dy, udx, udy);

        // A locked pointer produced no absolute motion: nothing to reposition,
        // notify, or re-enter. Everything below concerns the moved cursor.
        if locked {
            return;
        }

        runtime.ensure_cursor_image();

        let (x, y) = ((*cursor.as_ptr()).x, (*cursor.as_ptr()).y);

        // `wlr_scene_drag_icon` does not self-track the cursor (see
        // `Runtime::drag_icon_position`'s doc for the full story) — this is
        // the fix, called with the cursor's own freshly-updated layout
        // position. `.round()`, not truncation: a truncated `x as i32` on a
        // sub-pixel cursor position left the icon a pixel short of the
        // cursor in the downstream prototype that found this bug.
        runtime.reposition_drag_icon(x.round() as i32, y.round() as i32);

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::PointerMotion {
                x_milli: (x * 1000.0) as i64,
                y_milli: (y * 1000.0) as i64,
                time_msec,
            },
            deliver,
        );

        pointer_motion_to_focus(session, &frame, x, y, time_msec);
        frame.finish();
    }
}

unsafe extern "C" fn on_pointer_motion_absolute<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's
    // `events.motion_absolute`, whose data is a
    // `wlr_pointer_motion_absolute_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_motion_absolute_event>();
        let runtime = (*session).runtime;
        if !runtime.pointer_counts((*ev).pointer) {
            return;
        }
        runtime.notify_seat_activity();
        let Some(cursor) = runtime.cursor_ptr() else {
            return;
        };

        let device = &raw mut (*(*ev).pointer).base;
        let time_msec = (*ev).time_msec;

        // Where this absolute event *intends* to put the cursor, in layout
        // coordinates: the event carries normalised 0..1 coordinates, so ask
        // wlroots to map them exactly as `wlr_cursor_warp_absolute` would.
        let (cx0, cy0) = ((*cursor.as_ptr()).x, (*cursor.as_ptr()).y);
        let (mut lx, mut ly) = (cx0, cy0);
        let placed = runtime.placed_cursor_ptr();
        if let Some(cursor) = placed {
            sys::wlr_cursor_absolute_to_layout_coords(
                cursor.as_ptr(),
                device,
                (*ev).x,
                (*ev).y,
                &mut lx,
                &mut ly,
            );
        }
        // Deltas for relative-pointer clients: the intended layout position
        // minus the current one. An absolute event carries no separate
        // unaccelerated delta, so the same delta feeds both.
        let (dx, dy) = (lx - cx0, ly - cy0);

        // The frame every seat forward below goes through — the relay
        // handlers never touch the raw notifies.
        let frame = PointerFrame::of(runtime);

        let active = runtime.active_constraint();
        let locked = matches!(active, Some(c)
            if (*c.as_ptr()).type_
                == sys::wlr_pointer_constraint_v1_type::WLR_POINTER_CONSTRAINT_V1_LOCKED);
        match active {
            // LOCKED: freeze — skip the warp entirely.
            Some(_) if locked => {}
            // CONFINED: clamp the intended target into the region before
            // warping (the confine keys off the current position, which the
            // invariant keeps inside the region; if it has slipped out, the
            // `None` arm re-anchors).
            Some(c) => {
                let region = &raw const (*c.as_ptr()).region;
                match runtime.confine_motion(region, cx0, cy0, lx, ly) {
                    Some((cxc, cyc)) => runtime.warp_cursor(cxc, cyc),
                    None => {
                        runtime.reanchor_cursor_into_region(c);
                    }
                }
            }
            // Unconstrained: the ordinary absolute warp.
            None => {
                if let Some(cursor) = placed {
                    sys::wlr_cursor_warp_absolute(cursor.as_ptr(), device, (*ev).x, (*ev).y);
                }
            }
        }

        // The deltas for relative-pointer clients go out with the announce,
        // on the same terms as `on_pointer_motion`.
        emit_relative_motion(session, time_msec, dx, dy, dx, dy);

        if locked {
            return;
        }

        runtime.ensure_cursor_image();

        let (x, y) = ((*cursor.as_ptr()).x, (*cursor.as_ptr()).y);

        // See `on_pointer_motion`'s identical call for why this is here and
        // why `.round()`.
        runtime.reposition_drag_icon(x.round() as i32, y.round() as i32);

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::PointerMotion {
                x_milli: (x * 1000.0) as i64,
                y_milli: (y * 1000.0) as i64,
                time_msec,
            },
            deliver,
        );

        pointer_motion_to_focus(session, &frame, x, y, time_msec);
        frame.finish();
    }
}

unsafe extern "C" fn on_pointer_button<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's `events.button`,
    // whose data is a `wlr_pointer_button_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_button_event>();
        let runtime = (*session).runtime;
        let pressed = (*ev).state == sys::wl_pointer_button_state::WL_POINTER_BUTTON_STATE_PRESSED;
        if !runtime.note_button((*ev).pointer, (*ev).button, pressed) {
            return;
        }
        runtime.notify_seat_activity();
        let Some(cursor) = runtime.cursor_ptr() else {
            return;
        };
        runtime.ensure_cursor_image();

        let (x, y) = ((*cursor.as_ptr()).x, (*cursor.as_ptr()).y);

        // The frame every seat forward below goes through — the relay
        // handlers never touch the raw notifies.
        let frame = PointerFrame::of(runtime);

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::PointerButton {
                x_milli: (x * 1000.0) as i64,
                y_milli: (y * 1000.0) as i64,
                button: (*ev).button,
                pressed,
                time_msec: (*ev).time_msec,
            },
            deliver,
        );

        // Unconditional, unlike a key: there is no interception for a
        // button, so this always runs after the handler has had its say —
        // see `SeatHandler::pointer_button`'s own doc for why.
        if let Some(seat) = frame.seat() {
            let seat = seat.as_ptr();
            let time_msec = (*ev).time_msec;
            let notify = || {
                // The serial the notify returns is of no use here: nothing
                // in this crate cites it, and a client that needs it reads
                // it off its own `wl_pointer.button`.
                frame.send_button(time_msec, (*ev).button, (*ev).state);
            };
            let action = button_action(pressed, pointer_button_count(seat));
            // Also drops one that a drag, or the end of its surface, has
            // invalidated: a stale one must not outlive the surface it names.
            let held = grab_in_force(runtime, seat);
            if let Some(grab) = held
                && pointer_focused_surface(seat).is_null()
            {
                // What it was handed on to has gone, with no motion since.
                follow_into_popup(session, &frame, seat, grab, x, y);
            }
            let popups = runtime.popups_have_pointer();
            // A drag owns the routing of both the enter and the button. So does
            // a popup grab when the surface that was pressed is gone: it closes
            // the popups for a button that no surface gets, so there has to be
            // one before the button.
            let routes_itself = is_dragging(runtime, seat)
                || (popups && held.is_none() && action != ButtonAction::Begin);
            if routes_itself {
                enter_surface_under_cursor(session, &frame, x, y, time_msec);
                notify();
            } else {
                match action {
                    // The press that starts the chord. Enter/focus the
                    // surface under the cursor first, exactly as a motion
                    // would, so a click on a window that never got a prior
                    // motion event (the pointer warped there, say) still has
                    // pointer focus before the button reaches it — then take
                    // the grab from whatever that left focused.
                    ButtonAction::Begin => {
                        enter_surface_under_cursor(session, &frame, x, y, time_msec);
                        let pressed = (*seat).pointer_state.focused_surface;
                        runtime.focus_pressed_lock_surface(pressed);
                        notify();
                        record_pointer_grab(runtime, seat, x, y);
                    }
                    // A further button while the chord is held: the grabbed
                    // surface already has focus and must keep it, so no
                    // enter. With no grab recorded (a chord that began over
                    // empty space) the enter is equally pointless — focus is
                    // wherever the ordinary path last put it.
                    ButtonAction::Hold => notify(),
                    // The last button comes up. Notify first, so the release
                    // still reaches the surface that was pressed, and only
                    // then re-evaluate focus — which is what gives the
                    // surface the cursor now sits over its `enter`.
                    ButtonAction::End => {
                        notify();
                        runtime.set_pointer_grab(None);
                        enter_surface_under_cursor(session, &frame, x, y, time_msec);
                    }
                }
            }
        }
        frame.finish();
    }
}

unsafe extern "C" fn on_pointer_axis<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's `events.axis`,
    // whose data is a `wlr_pointer_axis_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_axis_event>();
        let runtime = (*session).runtime;
        if !runtime.pointer_counts((*ev).pointer) {
            return;
        }
        runtime.notify_seat_activity();
        let Some(cursor) = runtime.cursor_ptr() else {
            return;
        };
        runtime.ensure_cursor_image();

        // A scroll does not move the cursor; the position is read only so the
        // handler is told where the scroll happened, exactly as a button is.
        let (x, y) = ((*cursor.as_ptr()).x, (*cursor.as_ptr()).y);
        let axis = PointerAxis::from_raw((*ev).orientation);
        let source = AxisSource::from_raw((*ev).source);
        let relative_direction = AxisRelativeDirection::from_raw((*ev).relative_direction);
        let time_msec = (*ev).time_msec;

        // The frame every seat forward below goes through — the relay
        // handlers never touch the raw notifies.
        let frame = PointerFrame::of(runtime);

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::PointerAxis {
                x_milli: (x * 1000.0) as i64,
                y_milli: (y * 1000.0) as i64,
                axis,
                delta_milli: ((*ev).delta * 1000.0) as i64,
                delta_discrete: (*ev).delta_discrete,
                source,
                relative_direction,
                time_msec,
            },
            deliver,
        );

        // Unconditional after the handler, exactly like a button — see
        // `SeatHandler::pointer_axis`'s own doc.
        //
        // And, unlike a button, with no grab bookkeeping of its own. An
        // explicit seat grab's `wlr_seat_pointer_grab_interface.axis` is
        // honoured by `wlr_seat_pointer_notify_axis` itself, inside wlroots;
        // the implicit grab this crate keeps is established and torn down by
        // presses and releases alone, and a scroll mid-chord must land on the
        // surface that grab already pinned. So there is nothing to record,
        // drop, or re-enter here: no `enter_surface_under_cursor`, no
        // `set_pointer_grab`.
        frame.send_axis(
            time_msec,
            axis,
            (*ev).delta,
            (*ev).delta_discrete,
            source,
            relative_direction,
        );
        // The frame that closes the axis group, on the same terms as the
        // motion and button paths: one `notify_frame` per input event,
        // after the notify, only when a seat exists.
        frame.finish();
    }
}

/// A swipe began on a hardware pointer. Forwards the begin to gesture clients
/// through the [`GesturePhase`] token, then announces the finished forward to
/// the compositor (`Event::GestureBegan`) — the handler event fires whether
/// or not any gesture client exists, so shell-side gesture mapping works
/// without a gestures manager.
unsafe extern "C" fn on_pointer_swipe_begin<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's
    // `events.swipe_begin`, whose data is a `wlr_pointer_swipe_begin_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_swipe_begin_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let Some(pointer) = NonNull::new((*ev).pointer) else {
            return;
        };
        let time_msec = (*ev).time_msec;

        // The forward settles first; the event after it names the finished
        // forward, not a half-applied one.
        if let Some(phase) = GesturePhase::of(runtime) {
            phase.send_swipe_begin(time_msec, (*ev).fingers);
        }

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::GestureBegan(GestureId(pointer.as_ptr() as usize)),
            deliver,
        );
    }
}

/// A swipe moved. Forwards the update through the [`GesturePhase`] token;
/// no handler event — a gesture's middle is client traffic, and the
/// compositor already learned of the gesture from its begin.
unsafe extern "C" fn on_pointer_swipe_update<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's
    // `events.swipe_update`, whose data is a `wlr_pointer_swipe_update_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_swipe_update_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        if (*ev).pointer.is_null() {
            return;
        }
        let time_msec = (*ev).time_msec;

        if let Some(phase) = GesturePhase::of(runtime) {
            phase.send_swipe_update(time_msec, (*ev).dx, (*ev).dy);
        }
    }
}

/// A swipe ended — completed or cancelled. Forwards the end (consuming the
/// [`GesturePhase`] session, exactly like a completion consumes a cancel),
/// then announces it (`Event::GestureEnded`).
unsafe extern "C" fn on_pointer_swipe_end<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's `events.swipe_end`,
    // whose data is a `wlr_pointer_swipe_end_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_swipe_end_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let Some(pointer) = NonNull::new((*ev).pointer) else {
            return;
        };
        let time_msec = (*ev).time_msec;

        // The end forward (consuming the session) settles first; the event
        // after it names the finished gesture.
        if let Some(phase) = GesturePhase::of(runtime) {
            phase.send_swipe_end(time_msec, (*ev).cancelled);
        }

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::GestureEnded(GestureId(pointer.as_ptr() as usize)),
            deliver,
        );
    }
}

/// A pinch began on a hardware pointer. Same forward-then-announce shape as
/// `on_pointer_swipe_begin`.
unsafe extern "C" fn on_pointer_pinch_begin<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's
    // `events.pinch_begin`, whose data is a `wlr_pointer_pinch_begin_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_pinch_begin_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let Some(pointer) = NonNull::new((*ev).pointer) else {
            return;
        };
        let time_msec = (*ev).time_msec;

        if let Some(phase) = GesturePhase::of(runtime) {
            phase.send_pinch_begin(time_msec, (*ev).fingers);
        }

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::GestureBegan(GestureId(pointer.as_ptr() as usize)),
            deliver,
        );
    }
}

/// A pinch moved. Forwards the update (centre displacement, absolute scale,
/// relative rotation) through the [`GesturePhase`] token; no handler event,
/// on the same terms as
/// `on_pointer_swipe_update`.
unsafe extern "C" fn on_pointer_pinch_update<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's
    // `events.pinch_update`, whose data is a `wlr_pointer_pinch_update_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_pinch_update_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        if (*ev).pointer.is_null() {
            return;
        }
        let time_msec = (*ev).time_msec;

        if let Some(phase) = GesturePhase::of(runtime) {
            phase.send_pinch_update(time_msec, (*ev).dx, (*ev).dy, (*ev).scale, (*ev).rotation);
        }
    }
}

/// A pinch ended — completed or cancelled. Same end-then-announce shape as
/// `on_pointer_swipe_end`.
unsafe extern "C" fn on_pointer_pinch_end<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's `events.pinch_end`,
    // whose data is a `wlr_pointer_pinch_end_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_pinch_end_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let Some(pointer) = NonNull::new((*ev).pointer) else {
            return;
        };
        let time_msec = (*ev).time_msec;

        if let Some(phase) = GesturePhase::of(runtime) {
            phase.send_pinch_end(time_msec, (*ev).cancelled);
        }

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::GestureEnded(GestureId(pointer.as_ptr() as usize)),
            deliver,
        );
    }
}

/// A hold began on a hardware pointer — the fingers went down and have not
/// moved (a hold has no update). Same forward-then-announce shape as
/// `on_pointer_swipe_begin`.
unsafe extern "C" fn on_pointer_hold_begin<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's
    // `events.hold_begin`, whose data is a `wlr_pointer_hold_begin_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_hold_begin_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let Some(pointer) = NonNull::new((*ev).pointer) else {
            return;
        };
        let time_msec = (*ev).time_msec;

        if let Some(phase) = GesturePhase::of(runtime) {
            phase.send_hold_begin(time_msec, (*ev).fingers);
        }

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::GestureBegan(GestureId(pointer.as_ptr() as usize)),
            deliver,
        );
    }
}

/// A hold ended — completed or cancelled. Same end-then-announce shape as
/// `on_pointer_swipe_end`.
unsafe extern "C" fn on_pointer_hold_end<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live pointer's `events.hold_end`,
    // whose data is a `wlr_pointer_hold_end_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_pointer_hold_end_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let Some(pointer) = NonNull::new((*ev).pointer) else {
            return;
        };
        let time_msec = (*ev).time_msec;

        if let Some(phase) = GesturePhase::of(runtime) {
            phase.send_hold_end(time_msec, (*ev).cancelled);
        }

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::GestureEnded(GestureId(pointer.as_ptr() as usize)),
            deliver,
        );
    }
}

/// Map a touch device's normalised 0..1 coordinates to layout and hit-test
/// to the surface-local triple the seat notify wants.
///
/// `None` when there is no cursor to map with (none exists before the backend
/// creates one) or no surface under the point — both deliberate no-ops at the
/// callers, on the same terms as `on_pointer_motion_absolute`'s unmapped
/// fallback, which this shares: without a per-device output mapping (still
/// waived) the layout-wide mapping stands in, exactly as the cursor does for
/// unmapped absolute devices too.
///
/// # Safety
///
/// `touch` must be the live touch device the event arrived on — the mapping
/// reads its input-device base — and it must stay live for the call.
unsafe fn touch_layout_hit(
    runtime: &Runtime,
    touch: NonNull<sys::wlr_touch>,
    x: f64,
    y: f64,
) -> Option<(*mut sys::wlr_surface, f64, f64)> {
    let cursor = runtime.placed_cursor_ptr()?;
    // SAFETY: `touch` is live per the caller's contract, so its embedded
    // base is; `cursor` is this runtime's own live cursor; the out-params
    // are live stack locals.
    unsafe {
        let device = &raw mut (*touch.as_ptr()).base;
        let (mut lx, mut ly) = (0.0, 0.0);
        sys::wlr_cursor_absolute_to_layout_coords(cursor.as_ptr(), device, x, y, &mut lx, &mut ly);
        runtime.leaf_surface_at(lx, ly)
    }
}

/// Whether `touch_id` names a live touch point on this runtime's seat — the
/// same lookup [`TouchFrame::send_cancel`] resolves before cancelling, which
/// no-ops on a miss for the same reason the callers return on one: an id
/// never announced (or already gone) names no client to forward to.
///
/// `false` with no seat: points live on the seat, so a seatless runtime has
/// none to name.
///
/// Test-only: the relays gate on [`touch_point_forwardable`] (existence plus
/// the client half); this existence half survives for the fabricated-point
/// fixtures, which pin resolve-then-unlink without driving a forward.
#[cfg(test)]
fn touch_point_known(runtime: &Runtime, touch_id: i32) -> bool {
    let Some(seat) = runtime.seat_ptr() else {
        return false;
    };
    // SAFETY: `seat` is this runtime's own live seat (evicted by the
    // seat-destroy handler before wlroots frees it); the lookup only reads
    // the seat, and the table borrow ended inside `seat_ptr`, so no borrow
    // crosses this call.
    unsafe { !sys::wlr_seat_touch_get_point(seat.as_ptr(), touch_id).is_null() }
}

/// Whether `touch_id` names a live touch point with a non-null client — the
/// gate the up and motion relays check before forwarding.
///
/// Existence alone ([`touch_point_known`]) is not enough on those paths: the
/// up/motion notifies address the point's client, so a live point with a null
/// client would follow null into wlroots. This mirrors the pre-notify client
/// check inside [`TouchFrame::send_cancel`] (whose own doc gives the
/// wlroots-sets-it-at-creation rationale), except a miss here skips silently
/// — unlike the cancel relay, which must still clear the compositor — exactly
/// like the unknown-point arm: neither the forward nor the event happens.
///
/// `false` with no seat (points live on the seat), for an unknown id, or for
/// a clientless point.
fn touch_point_forwardable(runtime: &Runtime, touch_id: i32) -> bool {
    let Some(seat) = runtime.seat_ptr() else {
        return false;
    };
    // SAFETY: `seat` is this runtime's own live seat, as for
    // `touch_point_known`; the lookup only reads the seat, `client` is
    // compared and never dereferenced, and the table borrow ended inside
    // `seat_ptr`, so no borrow crosses this call.
    unsafe {
        let point = sys::wlr_seat_touch_get_point(seat.as_ptr(), touch_id);
        !point.is_null() && !(*point).client.is_null()
    }
}

/// A touch point went down — a finger landed. Forwards the down through
/// the [`TouchFrame`] token, then announces it (`Event::TouchDown`).
///
/// The device event carries normalised 0..1 coordinates, so they are mapped
/// to layout exactly as `on_pointer_motion_absolute` maps absolute pointer
/// events — the touch device was attached to the cursor at announce, so the
/// cursor owns the mapping — and hit-tested to the surface-local pair the
/// seat notify wants. A touch over no surface creates no point (the notify
/// requires a surface), so neither the forward nor the event happens there.
///
/// The announce is gated on the forward's serial: `0` means nothing went out
/// (no seat), so there is no down for the compositor to track.
unsafe extern "C" fn on_touch_down<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live touch device's
    // `events.down`, whose data is a `wlr_touch_down_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_touch_down_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let Some(touch) = NonNull::new((*ev).touch) else {
            return;
        };
        let time_msec = (*ev).time_msec;
        let touch_id = (*ev).touch_id;

        // Normalised 0..1 to layout plus the hit test, shared with
        // `on_touch_motion` — either miss is a deliberate no-op.
        let Some((surface, sx, sy)) = touch_layout_hit(runtime, touch, (*ev).x, (*ev).y) else {
            runtime.record_input_client(std::ptr::null_mut());
            return;
        };

        // The frame every seat forward below goes through — the relay
        // handlers never touch the raw notifies.
        let frame = TouchFrame::of(runtime);
        // SAFETY: `surface` was just hit-tested against this runtime's own
        // live scene, which is what `send_down` requires. The down serial
        // cites nothing in this crate (the drag path cites down serials
        // from its own test helper, not from here), so it is discarded —
        // the same reason `PointerFrame::send_button` discards its own.
        // A `0` serial means the forward went nowhere (no seat, or a tap
        // outside an open menu): skip the announce too, so the compositor
        // never tracks a point no client has.
        if frame.send_down(surface, time_msec, touch_id, sx, sy) == 0 {
            // As for a click outside a menu, which is nobody's.
            runtime.record_input_client(std::ptr::null_mut());
            return;
        }

        runtime.ensure_cursor_image();

        // The forward settled; announce the finished down, not a
        // half-applied one.
        let deliver = (*session).deliver;
        (*session)
            .dispatcher
            .emit(&*session, Event::TouchDown(TouchId(touch_id)), deliver);

        // Last, as for a button: a focus the handler moved ends what the user
        // did before. The handler may also have closed the surface.
        if let Some(seat) = runtime.seat_ptr() {
            let point = sys::wlr_seat_touch_get_point(seat.as_ptr(), touch_id);
            if !point.is_null() {
                runtime.record_input_client((*point).surface);
            }
        }
    }
}

/// A touch point moved. Forwards the motion through the [`TouchFrame`]
/// token; no handler event — a touch's middle is client traffic, and the
/// compositor already learned of the point from its down.
///
/// The point is resolved before anything else, on the same terms as
/// `on_touch_up` ([`touch_point_forwardable`]): a motion for an id never
/// announced — or for a live point with no client — skips the focus update
/// and the forward alike, rather than handing wlroots' notify a null client
/// to follow. Checked before the hit test so the miss needs no cursor and no
/// scene.
///
/// The point's focus is re-resolved every motion, on the same terms as
/// `Runtime::inject_touch_motion` (whose own doc gives the drag rationale):
/// wlroots' own refocus is a no-op when the surface already matches, so
/// this keeps `focus_surface` in sync unconditionally rather than tracking
/// "did it change" here.
///
/// The motion forward is fire-and-forget: `TouchFrame::send_motion` reports
/// no success, so unlike the down/up there is nothing to gate an announce
/// on — and there is no announce anyway. A seatless motion simply goes
/// nowhere.
unsafe extern "C" fn on_touch_motion<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live touch device's
    // `events.motion`, whose data is a `wlr_touch_motion_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_touch_motion_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let time_msec = (*ev).time_msec;
        let touch_id = (*ev).touch_id;

        // Unknown or clientless point: neither the focus update nor the
        // forward happens — the same skip as the up relay's miss arm.
        if !touch_point_forwardable(runtime, touch_id) {
            return;
        }

        let Some(touch) = NonNull::new((*ev).touch) else {
            return;
        };

        // Normalised 0..1 to layout plus the hit test, shared with
        // `on_touch_down`.
        // Off every surface there is nothing to resolve coordinates
        // against, so this is a deliberate no-op rather than notifying with
        // stale coordinates — the same terms as `inject_touch_motion`.
        let Some((surface, sx, sy)) = touch_layout_hit(runtime, touch, (*ev).x, (*ev).y) else {
            return;
        };

        let frame = TouchFrame::of(runtime);
        // Focus bookkeeping, not a client forward: the motion itself goes
        // through the frame below.
        if let Some(seat) = runtime.seat_ptr() {
            // SAFETY: `seat` is this runtime's own live seat; `surface` was
            // just hit-tested live. The table borrow ended inside
            // `seat_ptr`, so no borrow crosses this call.
            sys::wlr_seat_touch_point_focus(seat.as_ptr(), surface, time_msec, touch_id, sx, sy);
        }
        frame.send_motion(time_msec, touch_id, sx, sy);
    }
}

/// A touch point went up — the finger lifted. Forwards the up (consuming
/// nothing — the point is gone but the wire frame for it is a separate
/// device signal), then announces it (`Event::TouchUp`).
///
/// The point is resolved before anything else, with the existence half of the
/// lookup [`TouchFrame::send_cancel`] uses plus its client half
/// ([`touch_point_forwardable`]): unlike the down (which gates on a surface
/// hit), an up for an id never announced would otherwise forward and announce
/// a point nothing knows — and an up for a live point with no client would
/// hand wlroots' notify a null client to follow. Either miss skips BOTH the
/// forward and the event, exactly like the unknown-point arm.
///
/// The device plays no role here: the forward goes through the seat by
/// `touch_id` ([`TouchFrame::send_up`] takes no device), so a null
/// `(*ev).touch` — the device died mid-gesture — flows through the same
/// path: the seat point is released and the event clears the compositor's.
unsafe extern "C" fn on_touch_up<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live touch device's
    // `events.up`, whose data is a `wlr_touch_up_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_touch_up_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let time_msec = (*ev).time_msec;
        let touch_id = (*ev).touch_id;

        // Unknown point (never announced, or already gone) or a live point
        // with no client: neither the forward nor the event happens.
        if !touch_point_forwardable(runtime, touch_id) {
            return;
        }

        let deliver = (*session).deliver;

        // The forward settles first; the event after it names the finished
        // up. The up serial cites nothing here and is discarded, as for
        // `on_touch_down` — except a `0` serial means the forward went
        // nowhere, so the announce is skipped with it.
        let frame = TouchFrame::of(runtime);
        if frame.send_up(time_msec, touch_id) == 0 {
            return;
        }

        (*session)
            .dispatcher
            .emit(&*session, Event::TouchUp(TouchId(touch_id)), deliver);
    }
}

/// A touch gesture was cancelled wholesale. Forwards the cancel (consuming
/// the [`TouchFrame`] session, exactly like a frame consumes one), then
/// announces it (`Event::TouchCancelled`).
///
/// The device plays no role here either: the forward resolves the point
/// through the seat by `touch_id` ([`TouchFrame::send_cancel`] takes no
/// device), so a null `(*ev).touch` — the device died mid-gesture — flows
/// through the same path below. A stale id resolves to nothing and the
/// forward no-ops inside `send_cancel`, while the event still tells the
/// compositor to clear.
///
/// A [`CancelOutcome`] other than `Cancelled` from `send_cancel` still
/// emits below: the cancel notify addresses the point's client, so a miss
/// (the seat lost after the send started, or a clientless point — see
/// `send_cancel`'s own doc) means the client forward degraded, not that the
/// compositor should keep state it was told to clear. The event is the
/// specified degraded outcome, not a second forward.
///
/// The `ClientlessPoint` arm asserts here at the relay rather than relying
/// only on the gate inside `send_cancel` because this is where the degraded
/// forward meets the must-still-clear decision: the assert names the touch
/// id at the decision point, so a future change to the token-level gate
/// cannot silently degrade this relay. Clearing still happens on every arm —
/// the assert is loud, never a drop (and the crate has no Rust-side logging
/// channel, so `debug_assert!` plus this doc is the whole signal).
unsafe extern "C" fn on_touch_cancel<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live touch device's
    // `events.cancel`, whose data is a `wlr_touch_cancel_event`.
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_touch_cancel_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        let touch_id = (*ev).touch_id;

        let deliver = (*session).deliver;

        // The cancel forward (consuming the session) settles first; the
        // event after it names the finished clear. A stale id resolves to
        // nothing and the forward no-ops inside `send_cancel`, while the
        // event still tells the compositor to clear.
        let frame = TouchFrame::of(runtime);
        match frame.send_cancel(touch_id) {
            // A live point always has a client — wlroots sets it at
            // creation — so this arm is an invariant violation, loud in
            // debug. Clearing must still happen, so the assert never drops:
            // execution falls through to the emit below on every arm.
            // (In practice the token-level gate inside `send_cancel` fires
            // first in debug; this arm names the touch id at the relay's
            // own decision point so the relay never depends on that gate
            // alone. No logging call: the crate has no Rust-side channel.)
            CancelOutcome::ClientlessPoint => {
                debug_assert!(
                    false,
                    "touch cancel for a clientless point (touch id {touch_id}): \
                     wlroots sets the client at creation"
                );
            }
            CancelOutcome::Cancelled | CancelOutcome::NoSeat | CancelOutcome::UnknownPoint => {}
        }

        (*session)
            .dispatcher
            .emit(&*session, Event::TouchCancelled, deliver);
    }
}

/// A touch frame boundary: close the wire frame the downs/motions/ups since
/// the last one belong to. No handler event — a frame is grouping, not
/// notification, on the same terms as the pointer frame `PointerFrame`
/// closes without announcing.
unsafe extern "C" fn on_touch_frame<S: Handlers>(
    l: *mut sys::wl_listener,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` into a live touch device's
    // `events.frame`, which carries no event struct (`data` is unread).
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let runtime = (*session).runtime;
        TouchFrame::of(runtime).send_frame();
    }
}

/// A switch toggled. Records the position for [`Runtime::switch_state`],
/// then announces it (`Event::SwitchToggled`). There is no client forward
/// for switches — no protocol carries them — so the record and the event
/// are the whole of a toggle's observable effect.
///
/// The `let-else` miss arm below is provably dead, not a silent drop:
/// [`Registration::link_switch`] sets `BoundKind::Switch` once at link time,
/// `kind` is never assigned afterwards (every other use in this file is a
/// read in a `let-else` or a `matches!`), and the listener this fires on is
/// that registration's own — so it cannot name any other variant. The arm
/// stays a silent return all the same: an `unreachable!` would abort the
/// process from inside an `extern "C"` frame on an invariant the constructor
/// guarantees rather than the language enforcing, which is worse than
/// dropping one toggle.
unsafe extern "C" fn on_switch_toggle<S: Handlers>(
    l: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked by `on_new_input` via `link_switch` into one switch
    // device's `events.toggle`, whose data is a
    // `wlr_switch_toggle_event`. `data` names no device, so identity comes
    // from the bound slot (see [`BoundKind::Switch`]).
    unsafe {
        let bound = bound_of(l);
        let session = (*bound).session.cast::<Session<'_, S>>();
        let ev = data.cast::<sys::wlr_switch_toggle_event>();
        let runtime = (*session).runtime;
        runtime.notify_seat_activity();
        debug_assert!(
            matches!((*bound).kind, BoundKind::Switch(_)),
            "switch toggle fired without a bound switch"
        );
        let BoundKind::Switch(switch) = (*bound).kind else {
            return;
        };
        let switch_type = SwitchType::from_raw((*ev).switch_type);
        let on = (*ev).switch_state == sys::wlr_switch_state::WLR_SWITCH_STATE_ON;

        // The record settles first; the event after it names the finished
        // transition, not a half-applied one.
        runtime.note_switch_toggle(switch_type, on);

        let deliver = (*session).deliver;
        (*session).dispatcher.emit(
            &*session,
            Event::SwitchToggled(SwitchId(switch.as_ptr() as usize), on),
            deliver,
        );
    }
}

/// Borrow the output `id` names, if this session still knows of one.
///
/// The registry borrow is released before `f` runs: a handler can re-enter
/// wlroots (committing an output, say), which can fire a signal, which can take
/// the borrow mutably.
fn with_output<S>(session: &Session<'_, S>, id: OutputId, f: impl FnOnce(&Output<'_>)) {
    let raw = session.outputs.borrow().get(&id).map(|entry| entry.raw);
    let Some(raw) = raw else { return };

    // SAFETY: an entry is removed by `on_output_destroy`, which wlroots runs
    // from `events.destroy` before it frees the output, so a present entry
    // names a live output. The handle is created and dropped inside this call,
    // so it cannot outlive the handler `f` passes it to.
    //
    // The handle must also stay valid *for* the whole of `f`, which the entry
    // being present at this instant does not establish on its own — an output
    // is freed by wlroots, and wlroots only runs when something drives the
    // event loop. So the invariant is: no wlroots code *that can destroy an
    // output* runs between here and `f` returning. Stated that way on purpose —
    // `f` can reach wlroots, via `Output::commit`; what it cannot reach is
    // anything that frees the output. Two facts together give it, and both are
    // enforced rather than hoped for.
    //
    // First, `f` cannot drive the loop. `Dispatcher::emit` sets the thread's
    // handler flag for exactly this window and `EventLoop::dispatch` refuses
    // while it is set, so the one safe public route into wlroots' own
    // dispatching is shut — including via a `&Display` or a `&Backend` that
    // `f`'s state happens to hold, since neither offers another way in.
    // `Backend::run` is refused by its own `ReentryGuard` for the same reason.
    //
    // Second, `f` cannot reach wlroots directly. `Output` exposes only `id`,
    // `name` and `commit`, none of which can destroy an output. Whoever adds a
    // method that *can* — a `destroy`, or anything that lets wlroots tear the
    // output down mid-call — owes this line an answer, because that route
    // bypasses the flag entirely: the handle would still name freed memory for
    // the rest of `f`, and no re-lookup here can help, because `f` holds it.
    let output = unsafe { Output::from_raw_with_id(raw, id) };
    f(&output);
}

/// Route the five output events `deliver` and `deliver_all` handle identically —
/// `OutputCommitted`, `OutputDamaged`, `OutputPrecommitted`, `OutputBound` and
/// `OutputStateRequested` — returning whether `ev` was one of them.
///
/// One home rather than two copies so the take-at-delivery damage rule (see
/// [`take_pending_damage`]) cannot drift between the `run` and `run_all`
/// paths: `OutputDamaged` takes the pending slot here, and an empty slot
/// skips rather than inventing damage.
///
/// `NewOutput`/`Frame` stay in the callers deliberately, even though both
/// paths route them the same way today: each caller's match lists every
/// `Event` variant explicitly, so a future variant fails to compile until
/// both paths place it — folding the two most common arms into a shared
/// `bool` helper would hide them from that exhaustiveness pin. The events
/// the two paths route *differently* (`OutputPowerModeRequested`, delivered
/// by `deliver_all` and dropped by `deliver`) never enter here for the same
/// reason: the difference stays visible at the call sites.
fn deliver_shared_output_event<S: OutputHandler>(
    session: &Session<'_, S>,
    state: &mut S,
    ev: &Event,
) -> bool {
    match ev {
        Event::OutputCommitted(id, fields, when) => {
            with_output(session, *id, |output| {
                state.output_committed(output, *fields, *when)
            });
            true
        }
        Event::OutputDamaged(id) => {
            // Taken at delivery via the shared helper (see its doc for the
            // take-not-borrow rule); an empty slot skips rather than
            // inventing damage.
            if let Some(region) = take_pending_damage(session, *id) {
                with_output(session, *id, |output| state.output_damaged(output, region));
            }
            true
        }
        Event::OutputPrecommitted(id, fields, when) => {
            with_output(session, *id, |output| {
                state.output_precommitted(output, *fields, *when)
            });
            true
        }
        Event::OutputBound(id) => {
            with_output(session, *id, |output| state.output_bound(output));
            true
        }
        Event::OutputStateRequested(id, fields) => {
            with_output(session, *id, |output| {
                state.output_state_requested(output, *fields)
            });
            true
        }
        _ => false,
    }
}

/// Route an event to the matching handler method.
///
/// Ids are resolved here rather than carried as handles, which is what makes
/// deferral sound: an output destroyed between queueing and delivery is simply
/// absent from the registry and the event is dropped.
fn deliver<S: OutputHandler>(session: &Session<'_, S>, state: &mut S, ev: Event) {
    // Shared output events; anything else falls through to the match below —
    // see the helper's doc for which five and why.
    if deliver_shared_output_event(session, state, &ev) {
        return;
    }
    match ev {
        Event::NewOutput(id) => with_output(session, id, |output| state.new_output(output)),
        Event::OutputFrame(id) => with_output(session, id, |output| state.frame(output)),
        // Handled by the helper above; listed so the match stays exhaustive
        // without a wildcard swallowing future variants.
        Event::OutputCommitted(..)
        | Event::OutputDamaged(..)
        | Event::OutputPrecommitted(..)
        | Event::OutputBound(..)
        | Event::OutputStateRequested(..) => {}
        // No resolution to do, and nothing to drop the event for: the id
        // outlives the object on purpose, and the handler is told about the
        // destruction even though nothing is left to hand it.
        Event::OutputDestroyed(id) => state.destroyed(id),
        // Unreachable: `run` registers no fd sources. Dropped rather than
        // unreachable!() because this is on the path from an `extern "C"`
        // frame, where a panic aborts the process.
        Event::FdReady(..) => {}
        // Unreachable: `run` never registers an xdg shell, so it cannot
        // produce one of these either. Dropped for the same reason as
        // `FdReady` above.
        //
        // Same for every input event, and for the renderer's `lost` signal:
        // `run` never registers a seat or a renderer watch either
        // (`Backend::register_toplevel_and_input` is `run_all`'s hook; `run`
        // uses `no_extra`), so these cannot be produced on this path.
        Event::RendererLost
        | Event::RendererReplaced(..)
        | Event::NewToplevel(..)
        | Event::ToplevelInitialCommit(..)
        | Event::ToplevelMapped(..)
        | Event::ToplevelUnmapped(..)
        | Event::ToplevelTitleChanged(..)
        | Event::ToplevelDestroyed(..)
        | Event::ToplevelIconChanged(..)
        | Event::ToplevelTagChanged(..)
        | Event::ToplevelDescriptionChanged(..)
        | Event::RequestMaximize(..)
        | Event::RequestFullscreen(..)
        | Event::RequestMinimize(..)
        | Event::RequestMove(..)
        | Event::RequestResize(..)
        | Event::RequestShowWindowMenu(..)
        | Event::RequestDecorationMode(..)
        | Event::DecorationCreated(..)
        | Event::DecorationDestroyed(..)
        | Event::ServerDecorationChanged(..)
        | Event::NewLayerSurface(..)
        | Event::LayerSurfaceCommit(..)
        | Event::LayerSurfaceMapped(..)
        | Event::LayerSurfaceUnmapped(..)
        | Event::LayerSurfaceDestroyed(..)
        // Unreachable for the same reason the layer-surface events above are:
        // `run` never registers an xdg shell, so no popup can be announced on
        // this path. Dropped rather than `unreachable!()` because this is on
        // the path from an `extern "C"` frame, where a panic aborts.
        | Event::NewPopup(..)
        | Event::PopupInitialCommit(..)
        | Event::PopupMapped(..)
        | Event::PopupUnmapped(..)
        | Event::PopupReposition(..)
        | Event::PopupDestroyed(..)
        // Unreachable for the same reason the toplevel/layer/popup events
        // above are: `run` never registers an xdg shell or any other announce
        // site that installs the generic surface listeners, so none of these
        // can be produced on this path. Dropped rather than `unreachable!()`
        // because this is on the path from an `extern "C"` frame, where a
        // panic aborts.
        | Event::SurfaceCommitted(..)
        | Event::SurfaceMapped(..)
        | Event::SurfaceUnmapped(..)
        | Event::SurfaceDestroyed(..)
        | Event::SubsurfaceCreated(..)
        // And for the five scene-buffer observations: `run` installs no scene
        // observer (`no_scene_observer`), so nothing can ever have linked the
        // listeners that produce these.
        | Event::SceneBufferOutputEnter(..)
        | Event::SceneBufferOutputLeave(..)
        | Event::SceneBufferOutputsUpdate(..)
        | Event::SceneBufferOutputSample(..)
        | Event::SceneBufferFrameDone(..)
        | Event::Key { .. }
        | Event::PointerMotion { .. }
        | Event::PointerButton { .. }
        | Event::PointerAxis { .. }
        // Unreachable: `run` never registers a pointer-constraints,
        // relative-pointer or pointer-gestures manager either, for the same
        // reason — so no constraint commit, relative motion or gesture
        // begin/end can fire on this path. Touch and switch devices arrive
        // through `on_new_input`, which `run` never registers either, so
        // their events cannot fire here on the same grounds.
        | Event::RelativeMotion { .. }
        | Event::PointerConstraintCommitted(..)
        | Event::GestureBegan(..)
        | Event::GestureEnded(..)
        | Event::TouchDown(..)
        | Event::TouchUp(..)
        | Event::TouchCancelled
        | Event::GrabEnded
        | Event::SwitchToggled(..)
        // Unreachable: `run` never registers a session-lock manager either
        // (`Backend::register_toplevel_and_input` is `run_all`'s hook; `run`
        // uses `no_extra`), so this cannot be produced on this path.
        | Event::SessionLockChanged(..)
        | Event::SessionLockPresented(..)
        // Unreachable: `run` never registers a cursor-shape, xdg-activation,
        // gamma-control, power, ext-workspace or any other `run_all`-only
        // manager either, for the same reason as the session lock manager above
        // — so none of these can fire on this path.
        | Event::RequestSetShape(..)
        | Event::RequestActivate(..)
        | Event::SystemBellRing(..)
        | Event::ForeignToplevelActivate(..)
        | Event::ForeignToplevelClose(..)
        | Event::ForeignToplevelMaximize(..)
        | Event::ForeignToplevelMinimize(..)
        | Event::ForeignToplevelFullscreen(..)
        | Event::ForeignToplevelSetRectangle(..)
        | Event::WorkspaceCommit(..)
        | Event::SecurityContextCommitted(..)
        | Event::GammaControlChanged(..)
        | Event::OutputPowerModeRequested(..)
        // Unreachable: `run` never registers an input-method manager either
        // (`Backend::register_toplevel_and_input` is `run_all`'s hook; `run`
        // uses `no_extra`), so no input-method popup can be announced,
        // destroyed or repositioned — and no IME commit or deactivate
        // announced — on this path.
        | Event::InputMethodPopupCreated(..)
        | Event::InputMethodPopupDestroyed(..)
        | Event::InputMethodPopupRepositioned(..)
        | Event::InputMethodCommitted
        | Event::InputMethodDeactivated
        // Unreachable: `run` never registers an output manager either, for the
        // same reason — so no `apply` can fire on this path.
        | Event::OutputConfigurationApplied
        // Unreachable: `run` never registers shortcuts inhibit, tablet,
        // virtual-keyboard, virtual-pointer or transient-seat managers
        // either.
        | Event::ShortcutsInhibitorToggled(..)
        | Event::TabletToolUpdate(..)
        | Event::TabletPadUpdate(..)
        | Event::VirtualKeyboardCreated(..)
        | Event::VirtualPointerCreated(..)
        | Event::TransientSeatRequested(..) => {}
        // Unreachable: `run` never creates the Xwayland manager either
        // (`register_toplevel_and_input` is `run_all`'s hook; `run` uses
        // `no_extra`), so none of these can be produced on this path. Dropped
        // rather than `unreachable!()` for the same abort-on-panic reason as
        // `FdReady` above.
        #[cfg(wlr_has_xwayland)]
        Event::XwaylandReady
        | Event::NewXwaylandSurface(..)
        | Event::XwaylandSurfaceAssociate(..)
        | Event::XwaylandSurfaceUnassociate(..)
        | Event::XwaylandSurfaceMapped(..)
        | Event::XwaylandSurfaceUnmapped(..)
        | Event::XwaylandSurfaceDestroyed(..)
        | Event::XwaylandTitleChanged(..)
        | Event::XwaylandClassChanged(..)
        | Event::XwaylandDecorationsChanged(..)
        | Event::XwaylandRequestConfigure(..)
        | Event::XwaylandRequestMove(..)
        | Event::XwaylandRequestResize(..)
        | Event::XwaylandRequestMaximize(..)
        | Event::XwaylandRequestFullscreen(..)
        | Event::XwaylandRequestMinimize(..)
        | Event::XwaylandRequestActivate(..)
        | Event::XwaylandOverrideRedirectChanged(..) => {}
    }
}

/// Build a `Session` over `runtime` with `dispatcher` and `deliver` as its
/// routing, for tests.
///
/// The one construction site behind both `test_session` helpers, which differ
/// only in the dispatcher they pass: a null state pointer for delivery tests
/// whose event arms carry everything they read (a non-null one would alias
/// the `&mut S` the tests hand to `deliver_all` alongside the session), a
/// live one for tests that drive a callback directly (so a relay that emits
/// through the dispatcher delivers inline rather than queueing). The two
/// helpers differ in arity, so each module resolves its own `test_session`
/// by name.
///
/// `S` needs no bound here: nothing is delivered through this session
/// itself, so the `Handlers` obligation sits with the `deliver` fn pointer
/// the caller passes.
#[cfg(test)]
fn session_with_dispatcher<'r, S>(
    dispatcher: Dispatcher<S>,
    runtime: &'r Runtime,
    deliver: fn(&Session<'_, S>, &mut S, Event),
) -> Session<'r, S> {
    Session {
        dispatcher,
        outputs: RefCell::new(HashMap::new()),
        toplevels: RefCell::new(HashMap::new()),
        decorations: RefCell::new(HashMap::new()),
        server_decorations: RefCell::new(HashMap::new()),
        layers: RefCell::new(HashMap::new()),
        popups: RefCell::new(HashMap::new()),
        surfaces: RefCell::new(HashMap::new()),
        inputs: RefCell::new(HashMap::new()),
        drags: RefCell::new(HashMap::new()),
        shortcuts_inhibitors: RefCell::new(HashMap::new()),
        tablet_tools: RefCell::new(HashMap::new()),
        session_locks: RefCell::new(HashMap::new()),
        lock_surfaces: RefCell::new(HashMap::new()),
        scene_buffers: RefCell::new(HashMap::new()),
        pointer_constraints: RefCell::new(HashMap::new()),
        #[cfg(wlr_has_xwayland)]
        xwayland_surfaces: RefCell::new(HashMap::new()),
        applied_heads: RefCell::new(VecDeque::new()),
        runtime,
        deliver,
    }
}

/// Build a `Session` over `runtime` with `deliver` as its sink and a null
/// dispatcher state, for delivery tests whose event arms carry everything
/// they read — no tables, no live state.
///
/// The one construction site the three `*_delivery_tests` modules share
/// (plus the `Legacy` literals inside two of them), instead of four copies
/// of the same sixteen-field literal. See [`session_with_dispatcher`].
///
/// Tests that drive callbacks directly — where the relay emits through the
/// dispatcher into a live recorder — use `tests::test_session` instead,
/// which wires a live state pointer.
#[cfg(test)]
fn test_session<S>(
    runtime: &Runtime,
    deliver: fn(&Session<'_, S>, &mut S, Event),
) -> Session<'_, S> {
    session_with_dispatcher(Dispatcher::new(std::ptr::null_mut()), runtime, deliver)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ScratchSurface;
    use std::alloc::{Layout, alloc_zeroed, dealloc};

    /// The damage slot unions instead of replacing: two disjoint snapshots
    /// must both survive, or coalesced deliveries under-repaint. A
    /// replace-instead-of-union regression spans only the second box and
    /// fails the (4, 4) half of this assertion.
    #[test]
    fn damage_slot_unions_instead_of_replacing() {
        use crate::Box2D;
        let mut slot: Option<Region> = None;
        union_into(&mut slot, Region::from_box(Box2D::new(0, 0, 8, 8)));
        union_into(&mut slot, Region::from_box(Box2D::new(100, 100, 8, 8)));
        let region = slot.expect("slot holds both damages");
        assert!(
            region.contains_point(4, 4) && region.contains_point(104, 104),
            "union must span both damages, got {:?}",
            region.extents()
        );
    }

    /// Damage accumulates across emissions and survives to delivery as a
    /// union, through the session slot rather than around it: an empty
    /// snapshot lands nothing, two disjoint snapshots both land, and the take
    /// returns one region spanning both. A replace-instead-of-union regression
    /// in [`accumulate_damage`] (as opposed to [`union_into`], pinned above)
    /// spans only the second box and fails the (4, 4) half of the take
    /// assertion. The null-listener check pins the [`output_event_target`]
    /// hardening next to the dispatch path it guards.
    #[test]
    fn damage_accumulates_through_the_session_slot_to_delivery() {
        use crate::Box2D;
        let _serialised = crate::id::id_test_lock();

        let out = ScratchOutput::new();
        let mut state = Recorder::default();
        let p = &raw mut state;

        // SAFETY: `p` and `out.0` are live for the whole call and `state` is
        // reached only through `p` from here on.
        unsafe {
            announce(p, out.0, |session, id| {
                assert!(
                    !accumulate_damage(session, id, Region::new()),
                    "an empty snapshot lands nothing, so there is nothing to emit"
                );
                assert!(
                    accumulate_damage(session, id, Region::from_box(Box2D::new(0, 0, 8, 8))),
                    "the first damage must land"
                );
                assert!(
                    accumulate_damage(session, id, Region::from_box(Box2D::new(100, 100, 8, 8))),
                    "the second damage must union in rather than evict the first"
                );
                let region = take_pending_damage(session, id)
                    .expect("both damages must survive to delivery");
                assert!(
                    region.contains_point(4, 4) && region.contains_point(104, 104),
                    "delivery must repaint both damages, got {:?}",
                    region.extents()
                );

                assert!(
                    output_event_target::<Recorder>(std::ptr::null_mut()).is_none(),
                    "a null listener degrades to a dropped event, never a trap"
                );
            });
        }
    }

    /// A listener that is never emitted to by most of these tests; they
    /// exercise linking and unlinking, not delivery.
    unsafe extern "C" fn noop(_l: *mut sys::wl_listener, _data: *mut std::ffi::c_void) {}

    /// A bare `wl_signal` plus the liveness flag a real [`Backend`] would own.
    ///
    /// Neither a display, a backend, nor an id addon is involved, so these tests
    /// cannot perturb `id.rs`'s `DESTROY_COUNT`.
    struct Harness {
        signal: sys::wl_signal,
        alive: Cell<bool>,
    }

    impl Harness {
        /// Boxed, and initialised only *after* boxing, for the same reason
        /// `Bound` is boxed: `wl_signal_init` makes the list head point at
        /// itself, so moving the signal afterwards would leave those
        /// self-pointers naming the old address.
        fn new() -> Box<Self> {
            let mut h = Box::new(Harness {
                signal: sys::wl_signal {
                    listener_list: sys::wl_list {
                        prev: std::ptr::null_mut(),
                        next: std::ptr::null_mut(),
                    },
                },
                alive: Cell::new(true),
            });
            // SAFETY: `h.signal` is live and exclusively owned, `wl_signal_init`
            // only writes the two `wl_list` fields it owns, and the box's
            // contents do not move again for the rest of the harness's life.
            unsafe { sys::wl_signal_init(&raw mut h.signal) };
            h
        }
    }

    /// Whether a listener for `notify` is currently linked into `h`'s signal.
    ///
    /// Takes a raw pointer, and every test below reaches its harness only
    /// through the single raw pointer it derives up front. Materialising a
    /// `&Harness` or `&mut Harness` here would, under both Stacked and Tree
    /// Borrows, invalidate the provenance the intrusive list was built under —
    /// and `Registration::drop` later writes through pointers derived from it.
    /// This is the same discipline `dispatch::tests` uses for its state.
    ///
    /// # Safety
    ///
    /// `h` must point at a live `Harness` whose signal is initialised, and every
    /// listener linked into that signal must still be alive.
    unsafe fn is_linked(h: *mut Harness, notify: sys::wl_notify_func_t) -> bool {
        // SAFETY: the caller guarantees the list is walkable.
        unsafe { !sys::wl_signal_get(&raw mut (*h).signal, notify).is_null() }
    }

    /// The guard's whole purpose: a `Registration` is linked for exactly its
    /// own lifetime, and leaves the signal a valid, walkable, empty list.
    #[test]
    fn a_registration_links_on_construction_and_unlinks_on_drop() {
        let mut h = Harness::new();
        let hp = &raw mut *h;

        // SAFETY: `hp` is a live, exclusively-derived pointer to the boxed
        // harness, whose signal and flag both outlive the registration. `noop`
        // never touches the `Bound`, so a null session is fine.
        unsafe {
            assert!(!is_linked(hp, noop), "a fresh signal has no listeners");

            let reg = Registration::link_bare(
                &raw mut (*hp).signal,
                noop,
                std::ptr::null(),
                &raw const (*hp).alive,
            );
            assert!(is_linked(hp, noop), "link must register the listener");

            drop(reg);
            assert!(
                !is_linked(hp, noop),
                "drop must unlink, and leave a walkable empty list rather than a dangling one"
            );
        }
    }

    /// The bug that motivated making this a guard at all. `run` unlinks nothing
    /// explicitly; a fallible dispatch call returning `Err` through `?` used to
    /// skip the trailing unlink and free a still-linked listener. The next
    /// slice's integration test drives only the happy path, so nothing else
    /// covers this.
    #[test]
    fn an_early_return_still_unlinks() {
        /// Stands in for `loop_.dispatch(0)` failing mid-loop.
        fn failing_dispatch() -> Result<()> {
            Err(Error::Operation("simulated dispatch failure"))
        }

        fn link_then_fail(signal: *mut sys::wl_signal, alive: *const Cell<bool>) -> Result<()> {
            // SAFETY: the caller owns a live signal and flag that both outlive
            // this call.
            let _reg = unsafe { Registration::link_bare(signal, noop, std::ptr::null(), alive) };
            failing_dispatch()?;
            Ok(())
        }

        let mut h = Harness::new();
        let hp = &raw mut *h;

        // SAFETY: as in the test above.
        unsafe {
            let err = link_then_fail(&raw mut (*hp).signal, &raw const (*hp).alive);
            assert!(err.is_err(), "the harness function must take the `?` path");
            assert!(
                !is_linked(hp, noop),
                "the guard must unlink on the early-return path, not just the fall-through one"
            );
        }
    }

    /// The converse hazard: a multi-backend can free itself mid-dispatch, at
    /// which point unlinking is the use-after-free. A clear liveness flag must
    /// suppress the unlink entirely.
    ///
    /// Asserted by comparing the list head's `next` pointer before and after the
    /// drop. Nothing dereferences it — after a real backend death it would be
    /// dangling, which is exactly the point.
    #[test]
    fn a_dead_signal_is_not_unlinked_from() {
        let mut h = Harness::new();
        let hp = &raw mut *h;

        // SAFETY: as in the tests above.
        unsafe {
            let reg = Registration::link_bare(
                &raw mut (*hp).signal,
                noop,
                std::ptr::null(),
                &raw const (*hp).alive,
            );
            let linked_next = (*hp).signal.listener_list.next;
            assert_ne!(
                linked_next.cast_const(),
                &raw const (*hp).signal.listener_list,
                "the list is non-empty while the registration is linked"
            );

            // Stands in for `on_owner_destroy` having run.
            (*hp).alive.set(false);
            drop(reg);

            assert_eq!(
                (*hp).signal.listener_list.next,
                linked_next,
                "dropping a registration whose signal is already dead must not touch the list"
            );
        }
        // `h`'s signal now names a freed listener. Nothing reads it again, and
        // dropping the box only deallocates — exactly the state a real backend
        // death leaves behind.
    }

    /// The destroy watch end to end, against real libwayland: emitting the
    /// signal must run `on_owner_destroy`, which must recover its `Bound` via
    /// `bound_of` and clear the flag the whole design hangs on.
    #[test]
    fn emitting_destroy_clears_the_liveness_flag() {
        let mut h = Harness::new();
        let hp = &raw mut *h;

        // SAFETY: `hp` is a live, exclusively-derived pointer to the boxed
        // harness. The listener linked below stays alive across the emission,
        // and `wl_signal_emit_mutable` tolerates handlers that unlink, as this
        // one does. `on_owner_destroy` ignores its `data`, so
        // null is safe to pass here in a way it would not be for a signal whose
        // handlers dereference it.
        unsafe {
            let reg = Registration::link_bare(
                &raw mut (*hp).signal,
                on_owner_destroy,
                std::ptr::null(),
                &raw const (*hp).alive,
            );
            assert!((*hp).alive.get(), "the flag starts set");

            sys::wl_signal_emit_mutable(&raw mut (*hp).signal, std::ptr::null_mut());

            assert!(
                !(*hp).alive.get(),
                "the destroy watch must clear the flag when wlroots emits destroy"
            );

            assert!(
                !is_linked(hp, on_owner_destroy),
                "wlroots asserts that nobody listens any more"
            );

            // And having done so, the registration must now skip its unlink:
            // a second one would follow the null links that the first one left.
            drop(reg);
        }
    }

    /// wlroots destroys the backend by itself when it loses the session or the
    /// GPU, and aborts if anything still listens to it then. In a process of
    /// its own, as an abort would take the other tests along.
    #[test]
    fn the_backend_may_go_away_while_it_runs_and_while_it_does_not() {
        const CHILD: &str = "WLR_TEST_BACKEND_GOES_AWAY";
        let name = "backend::tests::the_backend_may_go_away_while_it_runs_and_while_it_does_not";
        let Some(runs) = std::env::var_os(CHILD) else {
            for runs in ["yes", "no"] {
                let out = std::process::Command::new(std::env::current_exe().expect("this test"))
                    .args(["--exact", name, "--nocapture"])
                    .env(CHILD, runs)
                    .output()
                    .expect("the child");
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(
                    out.status.success(),
                    "running: {runs}, {}: {err}",
                    out.status
                );
                assert!(err.contains("went away in order"), "nothing ran: {err}");
            }
            return;
        };

        #[derive(Default)]
        struct App {
            outputs: (u32, u32),
        }
        impl OutputHandler for App {
            fn new_output(&mut self, _: &Output<'_>) {
                self.outputs.0 += 1;
            }
            fn destroyed(&mut self, _: OutputId) {
                self.outputs.1 += 1;
            }
        }
        impl crate::ToplevelHandler for App {}
        impl crate::SeatHandler for App {}
        impl crate::FdHandler for App {}
        impl LoopHandler for App {}

        unsafe extern "C" fn destroy(backend: *mut std::ffi::c_void) {
            // SAFETY: the test passes its live backend, once.
            unsafe { sys::wlr_backend_destroy(backend.cast()) };
        }

        let _guard = crate::test_support::test_display_guard();
        crate::interest::tests::headless_env();
        let display = Display::new().expect("display");
        let backend = Backend::autocreate(&display.event_loop()).expect("backend");
        let runtime = Runtime::new().expect("runtime");
        runtime.init_graphics(&display, &backend).expect("graphics");
        runtime.create_seat(&display, "seat0").expect("seat");
        let mut app = App::default();
        let gone = Err(Error::Destroyed("wlr_backend"));
        if runs == "yes" {
            // From the loop and not from a handler, as when the session ends.
            // SAFETY: the loop is live, and so is the backend until the callback.
            unsafe {
                use sys::wayland_sys::ffi_dispatch;
                #[allow(unused_imports)]
                use sys::wayland_sys::server::*;
                ffi_dispatch!(
                    sys::wayland_sys::server::wayland_server_handle(),
                    wl_event_loop_add_idle,
                    backend.loop_.as_ptr(),
                    destroy,
                    backend.as_ptr().cast()
                );
            }
            let ended = backend.run_all(&display, &mut app, &runtime, Until::Stop);
            assert_eq!(ended, gone, "it neither hangs nor goes on");
            assert_eq!(app.outputs, (1, 1), "announced and gone");
        } else {
            let turn = backend.run_all(&display, &mut app, &runtime, Until::Turns(1));
            assert_eq!(turn, Ok(()));
            // SAFETY: the backend is live.
            unsafe { destroy(backend.as_ptr().cast()) };
        }
        let again = backend.run_all(&display, &mut app, &runtime, Until::Stop);
        assert_eq!(again, gone);
        drop(backend);
        drop(runtime);
        drop(display);
        eprintln!("went away in order");
    }

    /// A destroyed backend must be refused, and refused *distinguishably*:
    /// naming a C function that was never called would be a lie, and a consumer
    /// cannot tell "retry is pointless" from "the call failed" without this.
    #[test]
    fn the_liveness_gate_reports_destruction_rather_than_a_failed_call() {
        let alive = Cell::new(true);
        assert_eq!(
            alive_or_err(&alive),
            Ok(()),
            "a live backend passes the gate"
        );

        alive.set(false);
        assert_eq!(
            alive_or_err(&alive),
            Err(Error::Destroyed("wlr_backend")),
            "a dead backend is refused before anything dereferences it"
        );
        assert_ne!(
            alive_or_err(&alive),
            Err(Error::Operation("wlr_backend_start")),
            "and is not reported as a C call that failed, since none was made"
        );
    }

    /// A `run` already on the stack must refuse a second one.
    ///
    /// Reachable from safe code: `run` takes `&self`, `&Backend` is `Copy`, and
    /// a handler's state may hold one — so a handler can call `run` again. Two
    /// `run`s means two [`Dispatcher`]s over one `&mut S`, and neither can see
    /// the other's reentrancy guard, so the aliasing the guard exists to
    /// prevent happens anyway.
    #[test]
    fn a_second_run_is_refused_while_the_first_is_on_the_stack() {
        let outer = ReentryGuard::acquire().expect("the first run may proceed");
        assert_eq!(
            ReentryGuard::acquire().err(),
            Some(Error::Reentrant("Backend::run")),
            "a run entered from inside a handler must be refused, and named as \
             re-entry rather than as a C call that failed"
        );

        drop(outer);
        assert!(
            ReentryGuard::acquire().is_ok(),
            "a completed run must leave the next one free to start"
        );
    }

    /// The guard has to survive the `?` paths too — `run` returns early on a
    /// failed start and on every dispatch turn — or one error would lock the
    /// backend out of ever running again.
    #[test]
    fn an_early_return_releases_the_re_entry_guard() {
        fn acquire_then_fail() -> Result<()> {
            let _guard = ReentryGuard::acquire()?;
            Err(Error::Operation("simulated failure"))
        }

        assert!(acquire_then_fail().is_err());
        assert!(
            ReentryGuard::acquire().is_ok(),
            "the guard must clear the flag on the early-return path, or one \
             failed run would lock the backend out of ever running again"
        );
    }

    /// A zeroed, heap-allocated `wlr_output` with its addon set and the two
    /// signals this crate listens on initialised; freed on drop.
    ///
    /// Allocated rather than `std::mem::zeroed`-ed for the reason `output.rs`'s
    /// copy documents: `wlr_output` embeds `wl_listener`s whose bare function
    /// pointers are UB to *materialise* as a zero value, so the bytes are only
    /// ever touched through a raw pointer.
    struct ScratchOutput(*mut sys::wlr_output);

    impl ScratchOutput {
        fn new() -> Self {
            let layout = Layout::new::<sys::wlr_output>();
            // SAFETY: `wlr_output` has fields, so the layout is non-zero-sized
            // and `alloc_zeroed` returns either null (checked) or a suitably
            // aligned, zeroed allocation of exactly that size.
            let ptr = unsafe { alloc_zeroed(layout) }.cast::<sys::wlr_output>();
            assert!(!ptr.is_null(), "allocation failed");
            // SAFETY: `ptr` is a fresh, exclusively-owned, zeroed allocation
            // sized for a whole `wlr_output`, so all three of these fields are
            // in bounds; each initialiser writes only the `wl_list` fields it
            // owns. The allocation does not move again, which matters because
            // `wl_signal_init` makes each list head point at itself.
            unsafe {
                sys::wlr_addon_set_init(&raw mut (*ptr).addons);
                sys::wl_signal_init(&raw mut (*ptr).events.frame);
                sys::wl_signal_init(&raw mut (*ptr).events.destroy);
                // The output-signal listeners (`commit`, `damage`,
                // `precommit`, `bind`, `request_state`) link into these on
                // every announcement, exactly as on a real output — without
                // initialised heads `wl_signal_add` would corrupt the heap
                // through the zeroed list pointers.
                sys::wl_signal_init(&raw mut (*ptr).events.commit);
                sys::wl_signal_init(&raw mut (*ptr).events.damage);
                sys::wl_signal_init(&raw mut (*ptr).events.precommit);
                sys::wl_signal_init(&raw mut (*ptr).events.bind);
                sys::wl_signal_init(&raw mut (*ptr).events.present);
                sys::wl_signal_init(&raw mut (*ptr).events.request_state);
            }
            Self(ptr)
        }
    }

    impl Drop for ScratchOutput {
        fn drop(&mut self) {
            // SAFETY: the addon set was initialised in `new`, so finishing it
            // undoes exactly that — and runs the id addon's destroy hook, which
            // is why every test using this type holds `id_test_lock`.
            unsafe { sys::wlr_addon_set_finish(&raw mut (*self.0).addons) };
            // SAFETY: allocated by `alloc_zeroed` with this same layout in
            // `new`, and not used again after this point.
            unsafe { dealloc(self.0.cast::<u8>(), Layout::new::<sys::wlr_output>()) };
        }
    }

    /// Whether `signal` has no listeners left.
    ///
    /// # Safety
    ///
    /// `signal` must point at an initialised `wl_signal`.
    unsafe fn signal_is_empty(signal: *mut sys::wl_signal) -> bool {
        // SAFETY: the caller guarantees the head is initialised, and a `wl_list`
        // head is empty exactly when it points at itself. Only the head is read;
        // nothing walks into a listener.
        unsafe { (*signal).listener_list.next.cast_const() == &raw const (*signal).listener_list }
    }

    /// Build a `Session` over `state` and `runtime` with `deliver` as its sink,
    /// for tests that drive a callback directly.
    ///
    /// Generic over the handler state so relay-firing tests can use their own
    /// recorder: the dispatcher carries the live `state` pointer, so a relay
    /// that emits through it delivers inline rather than queueing. The
    /// null-dispatcher delivery tests use the top-level `test_session`
    /// instead; the two helpers differ in arity, so each resolves its own.
    /// Both are thin wrappers over [`session_with_dispatcher`](super::session_with_dispatcher).
    ///
    /// # Safety
    ///
    /// `state` must point at a live `S` that is not aliased by any live
    /// reference, and must outlive the returned `Session`'s use; `runtime` must
    /// outlive the session too.
    unsafe fn test_session<'r, S>(
        state: *mut S,
        runtime: &'r Runtime,
        deliver: fn(&Session<'_, S>, &mut S, Event),
    ) -> Session<'r, S> {
        super::session_with_dispatcher(Dispatcher::new(state), runtime, deliver)
    }

    /// Records what the gesture/touch/switch/relative relays delivered, so
    /// the relay-firing tests below can assert the full link → emit →
    /// deliver path rather than the routing alone. Every other handler
    /// method is defaulted, so these eight overrides are the whole
    /// `Handlers` bound `deliver_all` needs.
    #[derive(Default)]
    struct RelayRecorder {
        relative: Vec<(f64, f64, u32)>,
        constraints: Vec<ConstraintId>,
        began: Vec<GestureId>,
        ended: Vec<GestureId>,
        downs: Vec<TouchId>,
        ups: Vec<TouchId>,
        cancelled: u32,
        toggles: Vec<(SwitchId, bool)>,
    }

    impl OutputHandler for RelayRecorder {}
    impl crate::ToplevelHandler for RelayRecorder {}
    impl crate::FdHandler for RelayRecorder {}
    impl LoopHandler for RelayRecorder {}

    impl crate::SeatHandler for RelayRecorder {
        fn relative_motion(&mut self, dx: f64, dy: f64, time_msec: u32) {
            self.relative.push((dx, dy, time_msec));
        }

        fn pointer_constraint_committed(&mut self, id: ConstraintId) {
            self.constraints.push(id);
        }

        fn gesture_began(&mut self, id: GestureId) {
            self.began.push(id);
        }

        fn gesture_ended(&mut self, id: GestureId) {
            self.ended.push(id);
        }

        fn touch_down(&mut self, id: TouchId) {
            self.downs.push(id);
        }

        fn touch_up(&mut self, id: TouchId) {
            self.ups.push(id);
        }

        fn touch_cancelled(&mut self) {
            self.cancelled += 1;
        }

        fn switch_toggled(&mut self, id: SwitchId, on: bool) {
            self.toggles.push((id, on));
        }
    }

    /// Touch and switch bookkeeping, mirroring the tablet-pad analog: a
    /// recorded device resolves until its device forgets it.
    ///
    /// `record_touch`/`record_switch` flip [`Runtime::has_touch`]/
    /// [`Runtime::has_switch`] — the predicates
    /// [`update_seat_capabilities`] reads — and make
    /// [`Runtime::touch_state`]/[`Runtime::switch_state`] resolve; `forget`
    /// flips them back and the readers miss again. The capability half goes
    /// through a live seat: with one, the recompute pushes the recorded
    /// touch as the seat's `WL_SEAT_CAPABILITY_TOUCH` bit (a switch feeds no
    /// capability bit — no protocol carries switches — so only the touch bit
    /// is asserted) and forgetting clears it.
    #[test]
    fn touch_and_switch_record_resolve_and_forget() {
        // A live seat: the capability recompute and the state readers both
        // gate on it, so only a seated runtime exercises them past the miss
        // shape. Serialised with every other display test; the display dies
        // with this scope.
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");

        assert!(!runtime.has_touch(), "no touch device recorded yet");
        assert!(!runtime.has_switch(), "no switch device recorded yet");

        // SAFETY: non-zero layouts; null-checked below; scratch memory whose
        // addresses are only ever compared, never read or passed to FFI —
        // `record`/`forget`/`has_*` never dereference them.
        let touch =
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_touch>()) }.cast::<sys::wlr_touch>();
        let switch =
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_switch>()) }.cast::<sys::wlr_switch>();
        assert!(!touch.is_null() && !switch.is_null(), "allocation failed");
        // SAFETY: non-null per the assert; no reference is ever formed.
        let (touch_nn, switch_nn) = unsafe {
            (
                NonNull::new_unchecked(touch),
                NonNull::new_unchecked(switch),
            )
        };

        // Recorded: the capability predicates flip, the state readers
        // resolve, and the recompute pushes the touch bit to the live seat.
        runtime.record_touch(touch_nn);
        runtime.record_switch(switch_nn);
        assert!(runtime.has_touch(), "a recorded touch must count");
        assert!(runtime.has_switch(), "a recorded switch must count");
        assert!(
            runtime.touch_state().is_some(),
            "a seated runtime with a recorded touch has touch state"
        );
        runtime.note_switch_toggle(SwitchType::Lid, true);
        assert!(
            runtime.switch_state().is_some(),
            "a seated runtime with a recorded switch and an observed toggle has switch state"
        );
        update_seat_capabilities(&runtime);
        // SAFETY: `seat_ptr` is this runtime's own live seat, created above.
        let seat = runtime.seat_ptr().expect("seat was just created");
        assert_eq!(
            unsafe { (*seat.as_ptr()).capabilities } & WL_SEAT_CAPABILITY_TOUCH,
            WL_SEAT_CAPABILITY_TOUCH,
            "the recorded touch device must surface as the seat's touch capability"
        );

        // Forgotten: the predicates flip back, the readers miss again, and
        // the recompute clears the bit.
        runtime.forget_touch(touch_nn);
        runtime.forget_switch(switch_nn);
        assert!(!runtime.has_touch(), "a forgotten touch must stop counting");
        assert!(
            !runtime.has_switch(),
            "a forgotten switch must stop counting"
        );
        assert!(
            runtime.touch_state().is_none(),
            "with no touch device there is no touch state to report"
        );
        assert!(
            runtime.switch_state().is_none(),
            "with no switch device there is no switch position to report"
        );
        update_seat_capabilities(&runtime);
        // SAFETY: same seat, still live.
        assert_eq!(
            unsafe { (*seat.as_ptr()).capabilities } & WL_SEAT_CAPABILITY_TOUCH,
            0,
            "forgetting the only touch device must clear the touch capability"
        );

        // SAFETY: both entries are gone — nothing recorded names these
        // allocations — same layouts as allocated.
        unsafe {
            dealloc(touch.cast(), Layout::new::<sys::wlr_touch>());
            dealloc(switch.cast(), Layout::new::<sys::wlr_switch>());
        }
    }

    /// Shared scaffold for the swipe/pinch/hold begin/end relay tests: a
    /// scratch pointer device, fabricated begin/end signals linked through a
    /// live session, the two emissions with gesture-specific traffic between
    /// them, and teardown.
    ///
    /// `begin_notify`/`end_notify` are the link fns; `make_begin`/`make_end`
    /// build each test's own event structs (emitted here); `emit_middle`
    /// carries gesture-specific traffic between them — the swipe update
    /// (which links its own signal off `session_ptr`), a no-op for pinch
    /// and hold. Each test keeps only its distinct wiring (these five
    /// arguments) plus its asserts; the harness owns the alloc, the signal
    /// init, the links, both emissions and the free, and hands back the
    /// announced [`GestureId`].
    ///
    /// The forward every event would travel is skipped for lack of a manager
    /// before anything could read the scratch pointer, whose address is only
    /// ever compared (as the id) and null-checked, never dereferenced.
    ///
    /// # Safety
    ///
    /// `runtime` must outlive the call; `state` must be exclusively borrowed
    /// — the dispatcher carries a raw pointer to it and each emission
    /// delivers inline, so no handler may be on the stack and no reference
    /// to `state` may exist for the call.
    unsafe fn drive_gesture_begin_end<B, E>(
        runtime: &Runtime,
        state: &mut RelayRecorder,
        begin_notify: sys::wl_notify_func_t,
        end_notify: sys::wl_notify_func_t,
        make_begin: impl FnOnce(*mut sys::wlr_pointer) -> B,
        emit_middle: impl FnOnce(*mut sys::wlr_pointer, *const ()),
        make_end: impl FnOnce(*mut sys::wlr_pointer) -> E,
    ) -> GestureId {
        assert!(
            GesturePhase::of(runtime).is_none(),
            "no manager and no seat: nothing to forward through"
        );
        let p: *mut RelayRecorder = &raw mut *state;
        // SAFETY: `p` is derived from the exclusive `state` borrow and no
        // reference to `state` exists while the session below is alive;
        // `runtime` outlives the call per the contract. Each emission runs
        // with no handler on the stack, so `Dispatcher::emit` delivers it
        // inline rather than queueing it.
        unsafe {
            let session = test_session(p, runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: non-zero layout; null-checked below; a scratch pointer
            // device whose address is only ever compared (as the `GestureId`)
            // and null-checked, never dereferenced — the forward this event
            // would travel is skipped for lack of a manager before anything
            // could read it.
            let pointer =
                alloc_zeroed(Layout::new::<sys::wlr_pointer>()).cast::<sys::wlr_pointer>();
            assert!(!pointer.is_null(), "allocation failed");

            // SAFETY: live stack locals, initialised below, outliving the
            // registrations linked into them.
            let mut sig_begin: sys::wl_signal = std::mem::zeroed();
            let mut sig_end: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig_begin);
            sys::wl_signal_init(&mut sig_end);
            // SAFETY: the signals above are initialised and outlive the
            // registrations; `session_ptr` names the live session for the `S`
            // these notifies cast back to; null `alive` claims the signal
            // owners outlive the registrations, which stack order guarantees;
            // the dispatcher state `p` is live and unaliased, so each emit
            // delivers inline.
            let _begin = Registration::link_bare(
                &mut sig_begin,
                begin_notify,
                session_ptr,
                std::ptr::null(),
            );
            let _end =
                Registration::link_bare(&mut sig_end, end_notify, session_ptr, std::ptr::null());

            let mut begin = make_begin(pointer);
            sys::wl_signal_emit_mutable(
                &mut sig_begin,
                (&raw mut begin).cast::<std::ffi::c_void>(),
            );
            emit_middle(pointer, session_ptr);
            let mut end = make_end(pointer);
            sys::wl_signal_emit_mutable(&mut sig_end, (&raw mut end).cast::<std::ffi::c_void>());

            let id = GestureId(pointer as usize);

            // SAFETY: no registration names this allocation (only transient
            // event addresses did); same layout as allocated.
            dealloc(pointer.cast(), Layout::new::<sys::wlr_pointer>());
            id
        }
    }

    /// A swipe begin/end with no gestures manager and no seat: no forward is
    /// possible, but both handler events still fire — the specified degraded
    /// behaviour [`GesturePhase::of`](crate::runtime::GesturePhase) documents,
    /// driven here through linked listeners and fabricated signals rather
    /// than asserted on the token. The update between them carries no handler
    /// event and has no manager to forward through; driving it pins the quiet
    /// middle.
    #[test]
    fn swipe_begin_and_end_emit_without_a_manager_or_seat() {
        let runtime = Runtime::new().expect("runtime");
        let mut state = RelayRecorder::default();

        // SAFETY: `state` is exclusively borrowed for the call, `runtime`
        // outlives it, and no handler is on the stack — the harness's own
        // contract.
        let id = unsafe {
            drive_gesture_begin_end(
                &runtime,
                &mut state,
                on_pointer_swipe_begin::<RelayRecorder>,
                on_pointer_swipe_end::<RelayRecorder>,
                |pointer| sys::wlr_pointer_swipe_begin_event {
                    pointer,
                    time_msec: 10,
                    fingers: 3,
                },
                |pointer, session_ptr| {
                    // SAFETY: live stack local, initialised below,
                    // outliving the registration linked into it; session
                    // and dispatcher state as for the harness. No `unsafe`
                    // block of its own: this closure is lexically inside
                    // the test's `unsafe` block, which already covers it.
                    let mut sig_update: sys::wl_signal = std::mem::zeroed();
                    sys::wl_signal_init(&mut sig_update);
                    let _update = Registration::link_bare(
                        &mut sig_update,
                        on_pointer_swipe_update::<RelayRecorder>,
                        session_ptr,
                        std::ptr::null(),
                    );
                    let mut update = sys::wlr_pointer_swipe_update_event {
                        pointer,
                        time_msec: 11,
                        fingers: 3,
                        dx: 1.0,
                        dy: 2.0,
                    };
                    sys::wl_signal_emit_mutable(
                        &mut sig_update,
                        (&raw mut update).cast::<std::ffi::c_void>(),
                    );
                },
                |pointer| sys::wlr_pointer_swipe_end_event {
                    pointer,
                    time_msec: 12,
                    cancelled: false,
                },
            )
        };
        assert_eq!(state.began, vec![id], "begin must announce the pointer");
        assert_eq!(state.ended, vec![id], "end must announce the pointer");
    }

    /// A pinch begin/end with no gestures manager and no seat: same
    /// forward-skipped, event-still-fires shape as the swipe above.
    #[test]
    fn pinch_begin_and_end_emit_without_a_manager_or_seat() {
        let runtime = Runtime::new().expect("runtime");
        let mut state = RelayRecorder::default();

        // SAFETY: as for the swipe test — exclusive state, outliving
        // runtime, inline delivery.
        let id = unsafe {
            drive_gesture_begin_end(
                &runtime,
                &mut state,
                on_pointer_pinch_begin::<RelayRecorder>,
                on_pointer_pinch_end::<RelayRecorder>,
                |pointer| sys::wlr_pointer_pinch_begin_event {
                    pointer,
                    time_msec: 20,
                    fingers: 2,
                },
                |_, _| {},
                |pointer| sys::wlr_pointer_pinch_end_event {
                    pointer,
                    time_msec: 21,
                    cancelled: true,
                },
            )
        };
        assert_eq!(state.began, vec![id], "begin must announce the pointer");
        assert_eq!(
            state.ended,
            vec![id],
            "a cancelled end must announce like a completed one"
        );
    }

    /// A hold begin/end with no gestures manager and no seat: same shape as
    /// the swipe and pinch above (a hold has no update relay at all).
    #[test]
    fn hold_begin_and_end_emit_without_a_manager_or_seat() {
        let runtime = Runtime::new().expect("runtime");
        let mut state = RelayRecorder::default();

        // SAFETY: as for the swipe test — exclusive state, outliving
        // runtime, inline delivery.
        let id = unsafe {
            drive_gesture_begin_end(
                &runtime,
                &mut state,
                on_pointer_hold_begin::<RelayRecorder>,
                on_pointer_hold_end::<RelayRecorder>,
                |pointer| sys::wlr_pointer_hold_begin_event {
                    pointer,
                    time_msec: 30,
                    fingers: 1,
                },
                |_, _| {},
                |pointer| sys::wlr_pointer_hold_end_event {
                    pointer,
                    time_msec: 31,
                    cancelled: false,
                },
            )
        };
        assert_eq!(state.began, vec![id], "begin must announce the pointer");
        assert_eq!(state.ended, vec![id], "end must announce the pointer");
    }

    /// A seat made before the graphics has a cursor without a layout. wlroots
    /// asserts one in every call that moves such a cursor or maps through it,
    /// so each event has to leave it where it is.
    #[test]
    fn a_cursor_without_a_layout_stays_where_it_is() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");
        assert!(runtime.cursor_ptr().is_some());
        let before = runtime.pointer_position();
        let mut state = RelayRecorder::default();

        // SAFETY: the state outlives the session. The devices are zeroed
        // scratch allocations, of which only addresses are taken; the signals
        // are live locals, initialised before use, that outlive the
        // registrations made on them.
        unsafe {
            let pointer = alloc_zeroed(Layout::new::<sys::wlr_pointer>()).cast();
            let tablet = alloc_zeroed(Layout::new::<sys::wlr_tablet>()).cast();
            let touch = alloc_zeroed(Layout::new::<sys::wlr_touch>()).cast::<sys::wlr_touch>();
            let session = test_session(&raw mut state, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();
            let mut motion: sys::wl_signal = std::mem::zeroed();
            let mut absolute: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut motion);
            sys::wl_signal_init(&mut absolute);
            let _motion = Registration::link_bare(
                &mut motion,
                on_pointer_motion::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );
            let _absolute = Registration::link_bare(
                &mut absolute,
                on_pointer_motion_absolute::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            let mut ev: sys::wlr_pointer_motion_event = std::mem::zeroed();
            ev.pointer = pointer;
            (ev.delta_x, ev.delta_y) = (3.0, 4.0);
            sys::wl_signal_emit_mutable(&mut motion, (&raw mut ev).cast());
            let mut ev: sys::wlr_pointer_motion_absolute_event = std::mem::zeroed();
            ev.pointer = pointer;
            (ev.x, ev.y) = (0.5, 0.5);
            sys::wl_signal_emit_mutable(&mut absolute, (&raw mut ev).cast());
            runtime.warp_cursor(5.0, 6.0);
            assert_eq!(runtime.pointer_position(), before);

            note_tablet_tool_at(&runtime, tablet, 0.5, 0.5);
            assert_eq!(runtime.inner.tablet_tool_at.get(), None);
            let touch = NonNull::new(touch).expect("allocated");
            assert!(touch_layout_hit(&runtime, touch, 0.5, 0.5).is_none());

            dealloc(pointer.cast(), Layout::new::<sys::wlr_pointer>());
            dealloc(tablet.cast(), Layout::new::<sys::wlr_tablet>());
            dealloc(touch.as_ptr().cast(), Layout::new::<sys::wlr_touch>());
        }
    }

    /// A touch down with no cursor: the mapping has nothing to map with, so
    /// the relay returns before resolving anything and no down is announced.
    ///
    /// Gap note (not silence): the hit (`touch_layout_hit` `Some`) plus the
    /// gated forward-and-announce tail stay undriven in unit scope. The hit
    /// needs a scene holding a surface-backed node under the mapped point —
    /// a scene needs `init_graphics` over a real backend, and a
    /// surface-backed node needs a mapped client surface, neither of which
    /// unit scope has. The tail needs more still: the forward must mint a
    /// point with a non-zero serial, which needs that surface's client to
    /// hold `wl_touch` (see `enable_test_touch`'s doc). Cursor and seat do
    /// exist in unit scope (`create_seat` makes both), so the cursorless and
    /// seatless gates are pinned here and in integration; the hit and the
    /// tail are covered in integration by
    /// `touch_down_announces_with_id_to_a_wl_touch_client` (pointer.rs).
    /// This pins the gate.
    #[test]
    fn touch_down_without_a_cursor_is_a_quiet_no_op() {
        let runtime = Runtime::new().expect("runtime");
        assert!(
            runtime.cursor_ptr().is_none(),
            "no cursor was ever created on this runtime"
        );
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime, inline
        // delivery — as for the gesture tests.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: live stack signal, initialised below, outliving the
            // registration; session and dispatcher state as above.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _down = Registration::link_bare(
                &mut sig,
                on_touch_down::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            let mut ev = sys::wlr_touch_down_event {
                touch: std::ptr::null_mut(),
                time_msec: 10,
                touch_id: 7,
                x: 0.5,
                y: 0.5,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev).cast::<std::ffi::c_void>());

            assert!(state.downs.is_empty(), "no cursor, so no down may announce");
        }
    }

    /// A touch motion with no cursor: same gate as the down above — the relay
    /// returns before resolving anything. Motion carries no handler event, so
    /// the oracle is the absence of any delivery at all through the shared
    /// dispatcher.
    ///
    /// As for the down, the hit plus the focus-and-forward tail needs a scene
    /// with a surface-backed node and a `wl_touch`-holding client
    /// (integration); this pins the gate.
    #[test]
    fn touch_motion_without_a_cursor_is_a_quiet_no_op() {
        let runtime = Runtime::new().expect("runtime");
        assert!(
            runtime.cursor_ptr().is_none(),
            "no cursor was ever created on this runtime"
        );
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: as for the down test.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: as for the down test.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _motion = Registration::link_bare(
                &mut sig,
                on_touch_motion::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            let mut ev = sys::wlr_touch_motion_event {
                touch: std::ptr::null_mut(),
                time_msec: 11,
                touch_id: 7,
                x: 0.5,
                y: 0.5,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev).cast::<std::ffi::c_void>());

            assert!(
                state.downs.is_empty() && state.ups.is_empty() && state.cancelled == 0,
                "a cursorless motion must deliver nothing"
            );
        }
    }

    /// A touch motion for an unknown id — for a dead device with no point —
    /// and for a known id with no client: the point gate sits before the hit
    /// test, so all three miss with no cursor and no scene involved. Motion
    /// carries no handler event, so the oracle is the absence of any delivery
    /// at all through the shared dispatcher — the same skip as the up
    /// relay's miss arms (including its null-device arm, mirrored here).
    ///
    /// The clientless arm drives a fabricated point (null client by
    /// construction) through the relay itself — sound because the gate
    /// returns before the focus update or wlroots' notify could follow the
    /// null client, which is exactly what the gate exists to guarantee.
    #[test]
    fn touch_motion_for_an_unknown_or_clientless_point_forwards_nothing() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");
        let seat = runtime.seat_ptr().expect("seat was just created");
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime, inline
        // delivery — as for the gesture tests.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: non-zero layout; null-checked below; a scratch device
            // whose address is only ever carried by the event — the point
            // gate returns before the hit test could read it.
            let touch = alloc_zeroed(Layout::new::<sys::wlr_touch>()).cast::<sys::wlr_touch>();
            assert!(!touch.is_null(), "allocation failed");

            // SAFETY: live stack signal, initialised below, outliving the
            // registration; session and dispatcher state as above.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _motion = Registration::link_bare(
                &mut sig,
                on_touch_motion::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            // Unknown id: neither focus update nor forward.
            let mut ev = sys::wlr_touch_motion_event {
                touch,
                time_msec: 11,
                touch_id: 4242,
                x: 0.5,
                y: 0.5,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev).cast::<std::ffi::c_void>());
            assert!(
                state.downs.is_empty() && state.ups.is_empty() && state.cancelled == 0,
                "a motion for an unknown point must deliver nothing"
            );

            // Dead device, unknown id: likewise silent — the mirror of the
            // up relay's null-device arm. The point gate misses before the
            // device is ever read, so a device that died mid-gesture takes
            // the same exit as a live one with nothing to resolve.
            let mut ev_null = sys::wlr_touch_motion_event {
                touch: std::ptr::null_mut(),
                time_msec: 12,
                touch_id: 4243,
                x: 0.5,
                y: 0.5,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev_null).cast::<std::ffi::c_void>());
            assert!(
                state.downs.is_empty() && state.ups.is_empty() && state.cancelled == 0,
                "a motion with neither device nor point must deliver nothing"
            );

            // Known id with no client: the client half of the gate misses,
            // so the same skip — the focus update must never run with a
            // null client behind the point either.
            //
            // SAFETY: `seat` is this runtime's own live seat, outliving the
            // guard; the guard unlinks + frees on drop (including on
            // unwind), so the seat never outlives the entry.
            let fabricated = FabricatedPointGuard::link(seat, 7);
            assert!(
                fabricated.resolves(&runtime, 7),
                "the fabricated entry must resolve through the seat's own lookup"
            );
            let mut ev_clientless = sys::wlr_touch_motion_event {
                touch,
                time_msec: 13,
                touch_id: 7,
                x: 0.5,
                y: 0.5,
            };
            sys::wl_signal_emit_mutable(
                &mut sig,
                (&raw mut ev_clientless).cast::<std::ffi::c_void>(),
            );
            // Unlinked before asserting, with the entry held locally by the
            // guard: an assert failure below cannot skip the cleanup (and
            // the guard's `Drop` covers the unwind path too).
            drop(fabricated);
            assert!(
                state.downs.is_empty() && state.ups.is_empty() && state.cancelled == 0,
                "a motion for a clientless point must deliver nothing, like an unknown one"
            );

            // SAFETY: nothing registered names this allocation (only
            // transient event addresses did); same layout as allocated.
            dealloc(touch.cast(), Layout::new::<sys::wlr_touch>());
        }
    }

    /// An up for an id the seat never announced — or for a live point with
    /// no client: the resolve-first lookup misses (or the client half of it
    /// does), so neither the forward nor the event happens — with a live
    /// device attached to the event or a null one (a device that died
    /// mid-gesture takes the same gate: the forward goes through the seat by
    /// id and [`TouchFrame::send_up`] takes no device).
    ///
    /// Driven against a live seat (not merely a seatless runtime) so the
    /// `wlr_seat_touch_get_point` lookup itself runs and reports the miss; a
    /// seatless runtime takes the same exit one step earlier. The clientless
    /// arm drives a fabricated point (null client by construction) through
    /// the relay itself — sound because the relay's client gate returns
    /// before wlroots' notify could follow the null client, which is exactly
    /// what the gate exists to guarantee. Gap note (not silence): the
    /// known-with-client positive — forward plus emit, on either device
    /// state, with the non-zero serial the tail gates on — needs a live
    /// touch point with a client, which needs a client holding `wl_touch`
    /// (see `enable_test_touch`'s doc for why a headless seat cannot make
    /// one). It is covered in integration by
    /// `touch_up_announces_for_the_known_point` (pointer.rs).
    #[test]
    fn touch_up_for_an_unknown_point_announces_nothing() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");
        let seat = runtime.seat_ptr().expect("seat was just created");
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime, inline
        // delivery — as for the gesture tests.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // A live-but-unannounced device address: the event names a real
            // device, yet an id nothing ever downed. Never dereferenced on
            // this path — the unknown resolve returns before the device is
            // read — but really allocated, so no provenance is invented.
            //
            // SAFETY: non-zero layout; null-checked below.
            let touch = alloc_zeroed(Layout::new::<sys::wlr_touch>()).cast::<sys::wlr_touch>();
            assert!(!touch.is_null(), "allocation failed");

            // SAFETY: live stack signal, initialised below, outliving the
            // registration; session and dispatcher state as above.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _up = Registration::link_bare(
                &mut sig,
                on_touch_up::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            // Live device, unknown id: neither forward nor event.
            let mut ev = sys::wlr_touch_up_event {
                touch,
                time_msec: 12,
                touch_id: 4242,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev).cast::<std::ffi::c_void>());
            assert!(
                state.ups.is_empty(),
                "an up for an unknown point must announce nothing"
            );

            // Dead device, unknown id: likewise silent (the unknown arm).
            let mut ev_null = sys::wlr_touch_up_event {
                touch: std::ptr::null_mut(),
                time_msec: 13,
                touch_id: 4243,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev_null).cast::<std::ffi::c_void>());
            assert!(
                state.ups.is_empty(),
                "an up with neither device nor point must announce nothing"
            );

            // Live device, KNOWN id with no client: the client half of the
            // gate misses, so the same skip — the forward must never reach
            // wlroots' notify with a null client to follow.
            //
            // SAFETY: `seat` is this runtime's own live seat, outliving the
            // guard; the guard unlinks + frees on drop (including on
            // unwind), so the seat never outlives the entry.
            let fabricated = FabricatedPointGuard::link(seat, 7);
            assert!(
                fabricated.resolves(&runtime, 7),
                "the fabricated entry must resolve through the seat's own lookup"
            );
            let mut ev_clientless = sys::wlr_touch_up_event {
                touch,
                time_msec: 14,
                touch_id: 7,
            };
            sys::wl_signal_emit_mutable(
                &mut sig,
                (&raw mut ev_clientless).cast::<std::ffi::c_void>(),
            );
            // Unlinked before asserting, with the entry held locally by the
            // guard: an assert failure below cannot skip the cleanup (and
            // the guard's `Drop` covers the unwind path too).
            drop(fabricated);
            assert!(
                state.ups.is_empty(),
                "an up for a clientless point must announce nothing, like an unknown one"
            );

            // SAFETY: nothing registered names this allocation (only
            // transient event addresses did); same layout as allocated.
            dealloc(touch.cast(), Layout::new::<sys::wlr_touch>());
        }
    }

    /// An up with no seat: the point gate misses before anything resolves,
    /// so neither the forward nor the event happens — the seatless pair to
    /// the live-seat unknown arm above, which takes the same exit one step
    /// later. Needs no display: with no seat there is nothing to look up.
    /// A null device is carried because no device exists seatless; the
    /// relay returns before reading it either way.
    #[test]
    fn touch_up_without_a_seat_announces_nothing() {
        let runtime = Runtime::new().expect("runtime");
        assert!(
            runtime.seat_ptr().is_none(),
            "no seat was ever created on this runtime"
        );
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime, inline
        // delivery — as for the up test.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: live stack signal, initialised below, outliving the
            // registration; session and dispatcher state as above.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _up = Registration::link_bare(
                &mut sig,
                on_touch_up::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            let mut ev = sys::wlr_touch_up_event {
                touch: std::ptr::null_mut(),
                time_msec: 12,
                touch_id: 7,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev).cast::<std::ffi::c_void>());
            assert!(state.ups.is_empty(), "a seatless up must announce nothing");
        }
    }

    /// Scope guard for a fabricated `wlr_touch_point` linked into a live
    /// seat's `touch_points` list: unlinks and frees on drop, so an
    /// assertion failure between linkage and cleanup cannot leave the entry
    /// linked to corrupt later lookups — a cascading corruption the next
    /// `touch_point_known` or `send_cancel` in the same process would
    /// inherit. Tests drop the guard explicitly once the relay has run and
    /// assert afterwards; unwind safety comes from `Drop`, not from
    /// assert-before-cleanup ordering.
    struct FabricatedPointGuard {
        point: *mut sys::wlr_touch_point,
    }

    impl FabricatedPointGuard {
        /// Link a zeroed point with `touch_id` (client null by construction)
        /// into `seat`'s own `touch_points` list — exactly what
        /// `wlr_seat_touch_get_point` walks, so the resolve genuinely hits.
        ///
        /// # Safety
        ///
        /// `seat` must be this runtime's own live seat with an initialised
        /// `touch_points` head, and must outlive the returned guard.
        unsafe fn link(seat: NonNull<sys::wlr_seat>, touch_id: i32) -> Self {
            // SAFETY: `wlr_touch_point` is non-zero-sized, so `alloc_zeroed`
            // returns either null (checked below) or a suitably aligned,
            // zeroed allocation of exactly that size; only `touch_id` is
            // written, the client stays null by construction.
            let point = unsafe { alloc_zeroed(Layout::new::<sys::wlr_touch_point>()) }
                .cast::<sys::wlr_touch_point>();
            assert!(!point.is_null(), "allocation failed");
            // SAFETY: `point` is live and exclusively owned; `seat` is live
            // per the caller's contract.
            unsafe {
                (*point).touch_id = touch_id;
                sys::wayland_sys::server::wl_list_insert(
                    &raw mut (*seat.as_ptr()).touch_state.touch_points,
                    &raw mut (*point).link,
                );
            }
            Self { point }
        }

        /// Whether the guarded entry resolves through the seat's own lookup.
        fn resolves(&self, runtime: &Runtime, touch_id: i32) -> bool {
            touch_point_known(runtime, touch_id)
        }
    }

    impl Drop for FabricatedPointGuard {
        fn drop(&mut self) {
            // SAFETY: linked by `link` and unlinked exactly once here —
            // tests never unlink by hand, so reaching `Drop` proves it is
            // still linked (the cancel emit touches no list, and the
            // resolve-only test emits nothing at all); same layout as
            // allocated.
            unsafe {
                sys::wayland_sys::server::wl_list_remove(&raw mut (*self.point).link);
                dealloc(self.point.cast(), Layout::new::<sys::wlr_touch_point>());
            }
        }
    }

    /// A cancel flows through one path whatever the device: the forward
    /// resolves the point through the seat by id ([`TouchFrame::send_cancel`]
    /// takes no device), so a null `(*ev).touch` is not special-cased — a
    /// device that died mid-gesture releases the seat point exactly like a
    /// live one. For an unknown id the forward no-ops inside `send_cancel`
    /// (a [`CancelOutcome::UnknownPoint`]) while the event still tells the
    /// compositor to clear, on both device states alike; this pins that
    /// uniformity.
    ///
    /// Covered vs documented on this relay, all in one place. COVERED: the
    /// unknown-id arms on both device states (this test —
    /// [`CancelOutcome::UnknownPoint` forward, event still clears); the
    /// seatless arm (`touch_cancel_without_a_seat_still_clears` —
    /// [`CancelOutcome::NoSeat` forward, event still clears); the known
    /// clientless point in release
    /// (`touch_cancel_with_a_null_device_still_clears_a_known_point` —
    /// [`CancelOutcome::ClientlessPoint`] forward, event still clears) with
    /// its resolve half pinned in both modes
    /// (`touch_cancel_with_a_null_device_resolves_fabricated_entry`).
    /// DOCUMENTED ONLY: the [`CancelOutcome::Cancelled`] arm — the forward
    /// genuinely notified — needs a live touch point *with a client* plus a
    /// headless cancel trigger, and only the first half has since been
    /// built: `tests/common/client.rs` now offers the `wl_touch`-binding,
    /// mapped-surface helper (`spawn_touch_client`, driving the down, up,
    /// and cancel-precondition legs in pointer.rs), but nothing headless
    /// emits the cancel itself — no touch device for the hardware signal
    /// (no virtual-touch protocol, so `on_new_input` has no touch arm) and
    /// no public inject (`TouchFrame::send_cancel` is `pub(crate)`,
    /// `inject_touch_*` offers down/motion/up only). See
    /// `touch_cancel_has_no_headless_driver` for the precise missing piece.
    /// Fabricating either pointer is unsound: a dangling `wlr_seat_client`
    /// is dereferenced by the notify, and a point fabricated with a null
    /// client exercises the *clientless* arm instead (see
    /// `send_cancel_reports_each_miss_distinctly` and the resolve test's gap
    /// note). Until a headless cancel source exists, the relay's
    /// `Cancelled` match arm is reached on no unit path, and the emit below
    /// it is pinned by the three miss arms above.
    #[test]
    fn touch_cancel_flows_through_one_path_whatever_the_device() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: as for the up test.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: as for the up test — really allocated, never
            // dereferenced on these unknown-id paths.
            let touch = alloc_zeroed(Layout::new::<sys::wlr_touch>()).cast::<sys::wlr_touch>();
            assert!(!touch.is_null(), "allocation failed");

            // SAFETY: as for the up test.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _cancel = Registration::link_bare(
                &mut sig,
                on_touch_cancel::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            // Dead device, unknown id: the forward no-ops inside
            // `send_cancel`, but the event still fires — the uniform path,
            // exactly as on a live device.
            let mut ev_null = sys::wlr_touch_cancel_event {
                touch: std::ptr::null_mut(),
                time_msec: 14,
                touch_id: 99,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev_null).cast::<std::ffi::c_void>());
            assert_eq!(
                state.cancelled, 1,
                "a null device takes the same path: the forward no-ops and the event still clears"
            );

            // Live device, unknown id: the forward no-ops inside
            // `send_cancel`, but the event still fires — the preserved
            // contract, identical to the null-device arm above.
            let mut ev = sys::wlr_touch_cancel_event {
                touch,
                time_msec: 15,
                touch_id: 100,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev).cast::<std::ffi::c_void>());
            assert_eq!(
                state.cancelled, 2,
                "a cancel on a live device must still clear the compositor"
            );

            // SAFETY: as for the up test.
            dealloc(touch.cast(), Layout::new::<sys::wlr_touch>());
        }
    }

    /// The fabricated-entry half of the known-point cancel: a zeroed
    /// `wlr_touch_point` linked into the seat's own `touch_points` list —
    /// exactly what `wlr_seat_touch_get_point` walks — genuinely resolves
    /// (pinned via [`touch_point_known`]), and dropping the guard unlinks it
    /// again. The null client is compared, never followed, because
    /// `send_cancel` checks it before notifying; the up and motion relays
    /// gate on the same null the same way ([`touch_point_forwardable`]), so
    /// a fabricated point drives those relays soundly too (see
    /// `touch_up_for_an_unknown_point_announces_nothing`'s clientless arm) —
    /// only the cancel relay is left undriven here, for the unwind reason
    /// below rather than a soundness one.
    ///
    /// Why this test drives NO relay: a live point with no client is a
    /// programming error wlroots rules out at creation, so driving the
    /// cancel relay would trip the clientless gate inside `send_cancel`,
    /// whose debug panic would unwind across wlroots' C emit frames — where
    /// unwinding is unsound to catch. Debug therefore pins the resolve plus
    /// the token-level gate
    /// (`send_cancel_reports_a_clientless_point_as_unemitted`) and stops;
    /// the full relay is `touch_cancel_with_a_null_device_still_clears_a_known_point`,
    /// release-only. This test runs in both modes so the fixture honesty it
    /// pins is never cfg'd away.
    #[test]
    fn touch_cancel_with_a_null_device_resolves_fabricated_entry() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");
        let seat = runtime.seat_ptr().expect("seat was just created");

        // SAFETY: `seat` is this runtime's own live seat, outliving the
        // guard below.
        let fabricated = unsafe { FabricatedPointGuard::link(seat, 7) };
        assert!(
            fabricated.resolves(&runtime, 7),
            "the fabricated entry must resolve through the seat's own lookup"
        );
        drop(fabricated);
        assert!(
            !touch_point_known(&runtime, 7),
            "dropping the guard must unlink the entry again"
        );
    }

    /// A cancel for a KNOWN point with a null device: the forward is
    /// attempted — resolved through the seat by id, device-independent —
    /// and the event still emits. The live question on the uniform path now
    /// that the null-device special cases are gone (one forward-gated shape,
    /// no arms left to diverge).
    ///
    /// Release-only, by necessity rather than convenience: in debug the
    /// clientless gate inside `send_cancel` fires instead of emitting, and
    /// that panic would unwind across wlroots' C emit frames — unsound to
    /// drive, let alone catch. Debug pins the resolve half instead (see
    /// `touch_cancel_with_a_null_device_resolves_fabricated_entry`) plus the
    /// token-level gate (`send_cancel_reports_a_clientless_point_as_unemitted`).
    /// Here the forward quietly misses
    /// ([`CancelOutcome::ClientlessPoint`]) and the event still clears. NOTE:
    /// if CI never runs the release test profile, this clearing half is
    /// pinned nowhere in CI — the split is honest, not covered.
    ///
    /// The `Cancelled` arm (a live point *with* a client, forward genuinely
    /// notified) is beyond both halves: it needs a `wl_touch`-holding
    /// Wayland client unit scope cannot honestly construct — see the
    /// covered-vs-documented note on
    /// `touch_cancel_flows_through_one_path_whatever_the_device`.
    #[cfg(not(debug_assertions))]
    #[test]
    fn touch_cancel_with_a_null_device_still_clears_a_known_point() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");
        let seat = runtime.seat_ptr().expect("seat was just created");
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: `seat` is this runtime's own live seat, outliving the
        // guard; the guard unlinks + frees on drop (including on unwind),
        // so the seat never outlives the entry.
        let fabricated = unsafe { FabricatedPointGuard::link(seat, 7) };
        assert!(
            fabricated.resolves(&runtime, 7),
            "the fabricated entry must resolve through the seat's own lookup"
        );

        // SAFETY: live exclusive state pointer, outliving runtime, inline
        // delivery — as for the up test.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: live stack signal, initialised below, outliving the
            // registration; session and dispatcher state as above.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _cancel = Registration::link_bare(
                &mut sig,
                on_touch_cancel::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            let mut ev_null = sys::wlr_touch_cancel_event {
                touch: std::ptr::null_mut(),
                time_msec: 14,
                touch_id: 7,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev_null).cast::<std::ffi::c_void>());
        }
        // Unlinked before asserting, with the entry held locally by the
        // guard: an assert failure below cannot skip the cleanup (and the
        // guard's `Drop` covers the unwind path too).
        drop(fabricated);
        assert_eq!(
            state.cancelled, 1,
            "a null device on a known point: the forward quietly misses \
             and the event still clears"
        );
    }

    /// A cancel with no seat still clears: `send_cancel` answers
    /// [`CancelOutcome::NoSeat`] and the forward goes nowhere, but the event
    /// fires regardless — clearing must not depend on the client forward.
    /// Needs no display: with no seat there is nothing to look up and
    /// `notify_seat_activity` no-ops.
    #[test]
    fn touch_cancel_without_a_seat_still_clears() {
        let runtime = Runtime::new().expect("runtime");
        assert!(
            runtime.seat_ptr().is_none(),
            "no seat was ever created on this runtime"
        );
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime, inline
        // delivery — as for the up test.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: live stack signal, initialised below, outliving the
            // registration; session and dispatcher state as above.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _cancel = Registration::link_bare(
                &mut sig,
                on_touch_cancel::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            let mut ev = sys::wlr_touch_cancel_event {
                touch: std::ptr::null_mut(),
                time_msec: 16,
                touch_id: 7,
            };
            sys::wl_signal_emit_mutable(&mut sig, (&raw mut ev).cast::<std::ffi::c_void>());
            assert_eq!(
                state.cancelled, 1,
                "a seatless cancel must still clear the compositor"
            );
        }
    }

    /// A touch frame with no seat: `send_frame` no-ops, and the relay carries
    /// no event — driving it pins the relay, not just the token (which the
    /// seatless touch-frame test already covers).
    #[test]
    fn touch_frame_without_a_seat_is_a_quiet_no_op() {
        let runtime = Runtime::new().expect("runtime");
        assert!(
            runtime.seat_ptr().is_none(),
            "no seat was ever created on this runtime"
        );
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: as for the down test.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: as for the down test.
            let mut sig: sys::wl_signal = std::mem::zeroed();
            sys::wl_signal_init(&mut sig);
            let _frame = Registration::link_bare(
                &mut sig,
                on_touch_frame::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );

            sys::wl_signal_emit_mutable(&mut sig, std::ptr::null_mut());

            assert!(
                state.downs.is_empty() && state.ups.is_empty() && state.cancelled == 0,
                "a seatless frame must deliver nothing"
            );
        }
    }

    /// A switch toggle through a linked `toggle` listener: the position
    /// records and the event announces the bound switch's own address — plus
    /// an unknown wire type still announces (the `TabletMode` fallback),
    /// rather than dropping the toggle.
    #[test]
    fn switch_toggle_relay_records_and_announces() {
        let runtime = Runtime::new().expect("runtime");
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime, inline
        // delivery — as for the gesture tests.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: non-zero layout; null-checked below; a scratch switch
            // whose `events.toggle` is the only field ever touched
            // (initialised below) and whose address is only ever compared —
            // the toggle event names no device, so identity rides the
            // listener slot, never a dereference of this memory.
            let switch = alloc_zeroed(Layout::new::<sys::wlr_switch>()).cast::<sys::wlr_switch>();
            assert!(!switch.is_null(), "allocation failed");
            sys::wl_signal_init(&raw mut (*switch).events.toggle);
            // SAFETY: non-null per the assert; no reference is ever formed.
            let switch_nn = NonNull::new_unchecked(switch);

            // SAFETY: the toggle signal above is initialised and outlives the
            // registration; `session_ptr` names the live session for the `S`
            // the notify casts back to; null `alive` claims the signal owner
            // outlives the registration — the explicit `drop` below unlinks
            // before the scratch is freed.
            let _toggle = Registration::link_switch(
                &raw mut (*switch).events.toggle,
                on_switch_toggle::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
                switch_nn,
            );

            let mut lid_closed = sys::wlr_switch_toggle_event {
                time_msec: 10,
                switch_type: sys::wlr_switch_type::WLR_SWITCH_TYPE_LID,
                switch_state: sys::wlr_switch_state::WLR_SWITCH_STATE_ON,
            };
            sys::wl_signal_emit_mutable(
                &raw mut (*switch).events.toggle,
                (&raw mut lid_closed).cast::<std::ffi::c_void>(),
            );

            let id = SwitchId(switch as usize);
            assert_eq!(
                state.toggles,
                vec![(id, true)],
                "the toggle must announce the bound switch and its position"
            );

            // An unknown wire type degrades to the fallback instead of dying.
            let mut unknown = sys::wlr_switch_toggle_event {
                time_msec: 11,
                switch_type: sys::wlr_switch_type(0xFFFF),
                switch_state: sys::wlr_switch_state::WLR_SWITCH_STATE_OFF,
            };
            sys::wl_signal_emit_mutable(
                &raw mut (*switch).events.toggle,
                (&raw mut unknown).cast::<std::ffi::c_void>(),
            );
            assert_eq!(
                state.toggles,
                vec![(id, true), (id, false)],
                "an unknown switch type must still announce (as the fallback)"
            );

            // Tidy teardown first: drop the registration (unlinking from the
            // still-live signal) before freeing the scratch.
            drop(_toggle);
            // SAFETY: the only registration naming this allocation is gone;
            // same layout as allocated.
            dealloc(switch.cast(), Layout::new::<sys::wlr_switch>());
        }
    }

    /// The motion relays' shared tail, driven directly: finite deltas forward
    /// (a no-op here — no relative-pointer manager) and announce
    /// milli-quantized, while a non-finite delta in either pair drops the
    /// whole motion before either.
    ///
    /// The accelerated and unaccelerated pairs are DISTINCT on purpose: the
    /// event announces the unaccelerated pair, so identical pairs would let
    /// a dx/udx swap pass. A sub-milli case pins the truncation toward zero.
    /// A huge-but-finite case pins the post-scale guard: `1e306` is finite
    /// pre-scale but overflows to infinity when milli-quantized, so it must
    /// drop with no announce — and no forward either, the single gate sitting
    /// before both (the forward itself is unobservable here for lack of a
    /// relative-pointer manager, so the shared gate is the oracle for it).
    /// A second huge-but-finite case pins the `i64`-range guard past it:
    /// `1e300` survives milli-scaling as finite `1e303` yet would saturate
    /// the `as i64` cast into a wild jump, so it must drop with no announce
    /// either. The `dy`-alone and `udy`-alone cases below pin that EITHER
    /// member of either pair drops the whole motion, not just a corrupt
    /// `dx`/`udx`.
    ///
    /// A seat is required: seatless, the relay skips both, and there would
    /// be nothing to observe (pinned instead by
    /// `seatless_relative_motion_delivers_nothing` below). The full
    /// `on_pointer_motion` relay needs a cursor and a scene on top of the
    /// seat (integration); this pins the tail both relays share, NaN guard
    /// included. The forward-observable leg — a relative-pointer manager
    /// witnessing what clients got — is documented-only for the same
    /// reason: unit scope has no manager, so "no forward" below is read off
    /// the shared gate, never observed. It stays documented-only in
    /// integration too, and deliberately: driving finite deltas at a real
    /// relative-pointer client needs a headless pointer-motion source
    /// reaching the motion relays, and none exists — the hardware
    /// `wlr_pointer.events.motion` signal has no safe-API device headless
    /// (pointer injection is touch-only: `inject_touch_*`), and the one
    /// motion source a harness could build (a `wlr_virtual_pointer`
    /// protocol leg driving `create_virtual_pointer_manager`) is a second
    /// protocol object `tests/common/client.rs` does not speak. The
    /// manager-plus-`get_relative_pointer` client half is constructible
    /// today, but with nothing to move the pointer it could only assert
    /// silence — the same nothing the shared gate already pins. Until a
    /// headless motion source exists, the forward is inferred from that
    /// gate: it sits before both the client forward and the announce, so
    /// every drop pinned below dropped the forward too.
    #[test]
    fn relative_motion_relay_quantizes_and_guards() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime; no
        // handler is on the stack, so each call below delivers inline rather
        // than queueing.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = &raw const session;

            // SAFETY: `session_ptr` names the live harness session above —
            // the `S` this helper's contract requires — whose runtime and
            // dispatcher outlive the calls.
            emit_relative_motion(session_ptr, 7, 1.5, -2.5, 0.25, 0.75);
            assert_eq!(
                state.relative,
                vec![(0.25, 0.75, 7)],
                "the event must announce the unaccelerated pair, not the accelerated one"
            );

            emit_relative_motion(session_ptr, 8, 0.0, 0.0, 1.2349, -1.2349);
            assert_eq!(
                state.relative,
                vec![(0.25, 0.75, 7), (1.234, -1.234, 8)],
                "milli-quantizing must truncate toward zero (1234 milli announces 1.234)"
            );

            let pinned = vec![(0.25, 0.75, 7), (1.234, -1.234, 8)];
            emit_relative_motion(session_ptr, 9, f64::NAN, 0.0, 0.0, 0.0);
            assert_eq!(
                state.relative, pinned,
                "NaN dx must drop before the forward and the announce"
            );
            emit_relative_motion(session_ptr, 10, 1.0, f64::NAN, 1.0, 1.0);
            assert_eq!(
                state.relative, pinned,
                "NaN dy alone must drop the whole motion"
            );
            emit_relative_motion(session_ptr, 11, 1.0, f64::INFINITY, 1.0, 1.0);
            assert_eq!(
                state.relative, pinned,
                "infinite dy alone must drop the whole motion"
            );
            emit_relative_motion(session_ptr, 12, 1.0, 1.0, f64::INFINITY, 1.0);
            assert_eq!(
                state.relative, pinned,
                "infinite udx must drop before the forward and the announce"
            );
            emit_relative_motion(session_ptr, 13, 1.0, 1.0, 1.0, f64::INFINITY);
            assert_eq!(
                state.relative, pinned,
                "infinite udy alone must drop the whole motion"
            );
            emit_relative_motion(session_ptr, 14, 1.0, 1.0, 1.0, 1e306);
            assert_eq!(
                state.relative, pinned,
                "finite udy alone whose milli-scaling overflows must drop"
            );
            // `1e300` survives milli-scaling as finite `1e303` — past the
            // finiteness gate — yet would saturate the `as i64` cast into a
            // wild jump, so the `i64`-range guard must drop it with no
            // announce (and no forward — the single gate sits before both,
            // the oracle for the unobservable forward here).
            emit_relative_motion(session_ptr, 15, 1.0, 1.0, 1e300, 1e300);
            assert_eq!(
                state.relative, pinned,
                "huge-but-finite udx/udy must drop at the i64-range guard"
            );
            emit_relative_motion(session_ptr, 16, 1.0, 1.0, -1e300, 0.5);
            assert_eq!(
                state.relative, pinned,
                "a negative huge-but-finite udx must drop too (the guard compares magnitudes)"
            );
            // Only a scaling that actually overflows (`1e306 * 1000.0` is
            // `1e309`, past `f64::MAX`) trips the finiteness gate — kept as
            // the overflow pin alongside the range pin above.
            emit_relative_motion(session_ptr, 17, 1.0, 1.0, 1e306, 1e306);
            assert_eq!(
                state.relative, pinned,
                "non-finite deltas — and finite ones whose milli-scaling overflows — \
                 must drop before the forward and the announce"
            );
            // The boundary itself: `i64::MAX as f64` rounds UP to exactly
            // 2^63, so `>` would let precisely that magnitude through to a
            // saturating cast. `9.223372036854776e15 * 1000.0` is exactly
            // 2^63 — it must drop like every other out-of-range magnitude
            // (the symmetric `-2^63`, exactly `i64::MIN`, drops too: still a
            // wild jump, and one rule for both signs beats an asymmetric
            // carve-out).
            emit_relative_motion(session_ptr, 18, 1.0, 1.0, 9.223372036854776e15, 0.5);
            assert_eq!(
                state.relative, pinned,
                "exactly-2^63 milli magnitude must drop at the i64-range guard"
            );
            // The `udy`-alone mirrors of the `udx`-alone pins above: a
            // huge-but-finite `udy` with a small `udx` must drop at the same
            // guard — either member of the unaccelerated pair drops the
            // whole motion, not just a corrupt `udx`.
            emit_relative_motion(session_ptr, 19, 1.0, 1.0, 0.5, 1e300);
            assert_eq!(
                state.relative, pinned,
                "huge-but-finite udy alone must drop at the i64-range guard"
            );
            emit_relative_motion(session_ptr, 20, 1.0, 1.0, 0.5, 9.223372036854776e15);
            assert_eq!(
                state.relative, pinned,
                "exactly-2^63 udy milli magnitude must drop at the i64-range guard"
            );
            emit_relative_motion(session_ptr, 21, 1.0, 1.0, 0.5, -9.223372036854776e15);
            assert_eq!(
                state.relative, pinned,
                "exactly-(-2^63) udy milli magnitude must drop at the i64-range guard"
            );
        }
    }

    /// A relative motion with no seat: the shared tail skips both the forward
    /// and the announce, so finite in-range deltas deliver nothing — the
    /// seatless half of the relay's contract (the seated half is
    /// `relative_motion_relay_quantizes_and_guards` above). Needs no display:
    /// with no seat there is nothing to forward to, and the event would name
    /// motion no client saw.
    #[test]
    fn seatless_relative_motion_delivers_nothing() {
        let runtime = Runtime::new().expect("runtime");
        assert!(
            runtime.seat_ptr().is_none(),
            "no seat was ever created on this runtime"
        );
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime; no
        // handler is on the stack, so the call below delivers inline rather
        // than queueing.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = &raw const session;

            // SAFETY: `session_ptr` names the live harness session above —
            // the `S` this helper's contract requires — whose runtime and
            // dispatcher outlive the call. Finite and in range: the missing
            // seat, not any delta guard, is what must skip this.
            emit_relative_motion(session_ptr, 7, 1.5, -2.5, 0.25, 0.75);
            assert!(
                state.relative.is_empty(),
                "a seatless motion must announce nothing, however finite its deltas"
            );
        }
    }

    /// A `set_region` emission with its entry mapped: the scan finds the
    /// constraint and the commit announces its address.
    ///
    /// The entry is built exactly as `on_new_pointer_constraint` builds it —
    /// two listeners linked into fabricated signals, keyed by the destroy
    /// listener's address — so this drives the production scan, not a copy
    /// of it. The scan-miss arm is deliberately undriven: it is provably
    /// dead by eviction ordering (see the relay's own doc), and driving it
    /// would trip the `debug_assert!` this suite relies on not firing.
    #[test]
    fn constraint_set_region_relay_announces_the_committing_constraint() {
        let runtime = Runtime::new().expect("runtime");
        let mut state = RelayRecorder::default();
        let p = &raw mut state;

        // SAFETY: live exclusive state pointer, outliving runtime, inline
        // delivery — as for the gesture tests.
        unsafe {
            let session = test_session(p, &runtime, deliver_all::<RelayRecorder>);
            let session_ptr = (&raw const session).cast::<()>();

            // SAFETY: non-zero layout; null-checked below; a scratch
            // constraint whose two signal fields are the only ones ever
            // touched (both initialised below) and whose address is only
            // ever compared — the re-anchor arm cannot run with no active
            // constraint, so the memory is never read as a constraint.
            let constraint = alloc_zeroed(Layout::new::<sys::wlr_pointer_constraint_v1>())
                .cast::<sys::wlr_pointer_constraint_v1>();
            assert!(!constraint.is_null(), "allocation failed");
            sys::wl_signal_init(&raw mut (*constraint).events.set_region);
            sys::wl_signal_init(&raw mut (*constraint).events.destroy);
            // SAFETY: non-null per the assert; no reference is ever formed.
            let constraint_nn = NonNull::new_unchecked(constraint);

            // SAFETY: both signals above are initialised and outlive the
            // registrations (stack order below frees the scratch last);
            // session and dispatcher state as for the gesture tests.
            let set_region = Registration::link_bare(
                &raw mut (*constraint).events.set_region,
                on_pointer_constraint_set_region::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );
            let destroy = Registration::link_bare(
                &raw mut (*constraint).events.destroy,
                on_pointer_constraint_destroy::<RelayRecorder>,
                session_ptr,
                std::ptr::null(),
            );
            // Keyed by the destroy listener's address, exactly as
            // `on_new_pointer_constraint` keys it.
            let key = destroy.listener_addr();
            session.pointer_constraints.borrow_mut().insert(
                key,
                PointerConstraintListeners {
                    _set_region: set_region,
                    _destroy: destroy,
                    constraint: constraint_nn,
                },
            );

            sys::wl_signal_emit_mutable(
                &raw mut (*constraint).events.set_region,
                std::ptr::null_mut(),
            );

            let id = ConstraintId(constraint as usize);
            assert_eq!(
                state.constraints,
                vec![id],
                "the commit must announce the mapped constraint"
            );

            // Tidy teardown first: drop the entry (unlinking both listeners
            // from the still-live signals) before freeing the scratch.
            session.pointer_constraints.borrow_mut().remove(&key);
            // SAFETY: the only entry naming this allocation is gone; same
            // layout as allocated.
            dealloc(
                constraint.cast(),
                Layout::new::<sys::wlr_pointer_constraint_v1>(),
            );
        }
    }

    /// The keystone's delivery, driven directly: `install_surface_listeners`
    /// must link the five generic listeners on a real `wlr_surface`, the
    /// signals wlroots emits must reach the handler with the right ids, and the
    /// destroy signal must drop the runtime row and unlink every listener
    /// before the surface is freed.
    ///
    /// This is the positive path `tests/surfaces.rs` cannot reach on its own:
    /// it emits the exact signals wlroots emits
    /// (`wlr_surface.events.{commit,map,unmap,destroy}`), so if the linking in
    /// `install_surface_listeners`, the callbacks, or the `deliver_all` arms
    /// were removed, the recorder vectors below would stay empty and the
    /// assertions would fail. The `signal_is_empty` checks pin the other half —
    /// that a destroy unlinks rather than merely stops routing.
    #[test]
    fn generic_surface_listeners_link_deliver_and_unlink() {
        let _serialised = crate::id::id_test_lock();

        let mut state = Recorder::default();
        let p = &raw mut state;
        let scratch = ScratchSurface::new_with_signals();

        // SAFETY: `p` is a live, exclusively-derived pointer to `state` and no
        // reference to `state` exists; `scratch` and `runtime` outlive the
        // session. Each emission below runs with no handler on the stack, so
        // `Dispatcher::emit` delivers it inline rather than queueing it.
        unsafe {
            let runtime = Runtime::new().expect("runtime");
            let session = test_session(p, &runtime, deliver_all::<Recorder>);
            let session_ptr = &raw const session;
            let surface = scratch.raw;

            assert!(
                signal_is_empty(&raw mut (*surface).events.commit),
                "a fresh surface has no listener"
            );

            let (id, newly_linked) =
                install_surface_listeners(session_ptr, surface).expect("installed");
            assert!(newly_linked, "the first install links the listeners");
            assert!(
                !signal_is_empty(&raw mut (*surface).events.commit),
                "the commit listener is linked"
            );
            assert!(runtime.surface(id).is_some(), "the id resolves");

            let (again, newly_linked_again) =
                install_surface_listeners(session_ptr, surface).expect("reinstalled");
            assert_eq!(again, id, "a second install keeps the id");
            assert!(
                !newly_linked_again,
                "and reports that it linked nothing new"
            );

            sys::wl_signal_emit_mutable(&raw mut (*surface).events.commit, std::ptr::null_mut());
            sys::wl_signal_emit_mutable(&raw mut (*surface).events.map, std::ptr::null_mut());
            sys::wl_signal_emit_mutable(&raw mut (*surface).events.unmap, std::ptr::null_mut());

            assert_eq!(
                state.surface_committed,
                vec![id],
                "commit reaches the handler"
            );
            assert_eq!(state.surface_mapped, vec![id], "map reaches the handler");
            assert_eq!(
                state.surface_unmapped,
                vec![id],
                "unmap reaches the handler"
            );
            assert!(state.surface_destroyed.is_empty(), "not destroyed yet");

            sys::wl_signal_emit_mutable(&raw mut (*surface).events.destroy, std::ptr::null_mut());

            assert_eq!(
                state.surface_destroyed,
                vec![id],
                "destroy reaches the handler"
            );
            assert!(
                runtime.surface(id).is_none(),
                "the row is dropped before the surface is freed"
            );
            assert!(
                session.surfaces.borrow().is_empty(),
                "the listener row is removed"
            );
            for (label, sig) in [
                ("commit", &raw mut (*surface).events.commit),
                ("map", &raw mut (*surface).events.map),
                ("unmap", &raw mut (*surface).events.unmap),
                ("destroy", &raw mut (*surface).events.destroy),
            ] {
                assert!(
                    signal_is_empty(sig),
                    "the {label} listener is unlinked on destroy"
                );
            }
        }
    }

    /// A child sub-surface is announced once, whatever the signal does.
    ///
    /// `new_subsurface` is emitted on the parent's committed state and the
    /// crate must map it to exactly one `SubsurfaceCreated`. The second
    /// emission below must be suppressed because `install_surface_listeners`
    /// reports the child was already linked; without that guard the event is a
    /// function of the signal's bookkeeping rather than of the child being
    /// newly discovered.
    #[test]
    fn new_subsurface_is_announced_once_per_child() {
        let _serialised = crate::id::id_test_lock();

        let mut state = Recorder::default();
        let p = &raw mut state;
        let parent = ScratchSurface::new_with_signals();
        let child = ScratchSurface::new_with_signals();
        // The signal payload is the `wlr_subsurface`; only its `surface` field
        // is ever read, so a zeroed stack value with that one field set is a
        // faithful stand-in and needs no allocation or free.
        let mut sub = std::mem::MaybeUninit::<sys::wlr_subsurface>::zeroed();
        // SAFETY: `sub` is a live, exclusively-owned `MaybeUninit` on this
        // stack frame, and writing the `surface` field of the zeroed bytes is
        // in bounds.
        unsafe { (*sub.as_mut_ptr()).surface = child.raw };
        let sub = sub.as_mut_ptr();

        // SAFETY: `p` is a live, exclusively-derived pointer to `state` and no
        // reference to `state` exists; `parent`, `child` and `sub` all outlive
        // the session, and the emissions run with no handler on the stack, so
        // each is delivered inline.
        unsafe {
            let runtime = Runtime::new().expect("runtime");
            let session = test_session(p, &runtime, deliver_all::<Recorder>);
            let session_ptr = &raw const session;

            let (parent_id, _) =
                install_surface_listeners(session_ptr, parent.raw).expect("parent installed");

            sys::wl_signal_emit_mutable(&raw mut (*parent.raw).events.new_subsurface, sub.cast());
            sys::wl_signal_emit_mutable(&raw mut (*parent.raw).events.new_subsurface, sub.cast());

            let announcement = *state
                .subsurface_created
                .first()
                .expect("the child is announced");
            assert_eq!(announcement.0, parent_id, "the parent id is delivered");
            assert_eq!(
                state.subsurface_created.len(),
                1,
                "a repeated signal for the same child must not announce it twice"
            );
            assert!(
                runtime.surface(announcement.1).is_some(),
                "the child is tracked under the announced id"
            );
        }
    }

    /// Drive a manager-scoped handler (`set_icon`/`set_tag`/`set_description`)
    /// exactly as wlroots would, through its own signal.
    ///
    /// # Safety
    ///
    /// `session` must be a live session pointer for `Recorder` that outlives
    /// the call, and `data` must be null or a live event of the kind `notify`
    /// reads, valid for the emission.
    unsafe fn drive_bare(
        session: *const Session<'_, Recorder>,
        notify: sys::wl_notify_func_t,
        data: *mut std::ffi::c_void,
    ) {
        // SAFETY: mirrors `drive_output_config` — the harness signal and its
        // flag outlive the registration, which unlinks (declared after the
        // harness) while the session it names is still alive.
        unsafe {
            let mut h = Harness::new();
            let hp = &raw mut *h;
            let _reg = Registration::link_bare(
                &raw mut (*hp).signal,
                notify,
                session.cast::<()>(),
                std::ptr::null(),
            );
            sys::wl_signal_emit_mutable(&raw mut (*hp).signal, data);
        }
    }

    /// A zeroed `wlr_xdg_toplevel` wired to a live surface through a zeroed
    /// `wlr_xdg_surface`: the shape `toplevel_id_of_toplevel` reads. The
    /// surface's addon set is initialised (so the id lookup is sound) but
    /// carries no id, which is what makes this toplevel untracked; `track`
    /// mints one and records it, turning the same allocation tracked.
    struct ScratchUntrackedToplevel {
        toplevel: *mut sys::wlr_xdg_toplevel,
        role: *mut sys::wlr_xdg_surface,
        surface: ScratchSurface,
    }

    impl ScratchUntrackedToplevel {
        fn new() -> Self {
            let role = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xdg_surface>()) }
                .cast::<sys::wlr_xdg_surface>();
            assert!(!role.is_null(), "allocation failed");
            let toplevel = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xdg_toplevel>()) }
                .cast::<sys::wlr_xdg_toplevel>();
            assert!(!toplevel.is_null(), "allocation failed");
            let surface = ScratchSurface::new();
            // SAFETY: each pointer is a fresh, exclusively-owned, zeroed
            // allocation sized for its own type; these writes only touch the
            // named fields, all in bounds. The surface's addon set was
            // initialised by `ScratchSurface::new`.
            unsafe {
                (*role).surface = surface.raw;
                (*toplevel).base = role;
            }
            Self {
                toplevel,
                role,
                surface,
            }
        }

        /// Mint the surface's id and record this toplevel as tracked under it.
        ///
        /// The scene tree is faked with a dangling pointer: `with_toplevel`
        /// never touches it, and the recorder below reads only the id, so no
        /// scene object is needed for the delivery path under test.
        ///
        /// # Safety
        ///
        /// `runtime` must outlive the returned id's use as a tracked toplevel.
        unsafe fn track(&self, runtime: &Runtime) -> ToplevelId {
            // SAFETY: the surface is live with an initialised addon set, so
            // minting its id is sound; the toplevel and the dangling tree
            // outlive the test body, and neither is dereferenced through.
            unsafe {
                let id = ToplevelId(ensure_id_raw(&raw mut (*self.surface.raw).addons));
                let raw = NonNull::new(self.toplevel).expect("allocation failed");
                runtime.record_toplevel(id, raw, NonNull::dangling());
                id
            }
        }
    }

    impl Drop for ScratchUntrackedToplevel {
        fn drop(&mut self) {
            // SAFETY: each pointer was allocated by `alloc_zeroed` with the
            // matching layout in `new`, is still exclusively owned, and
            // nothing else frees or aliases it. The surface frees itself.
            unsafe {
                dealloc(self.toplevel.cast(), Layout::new::<sys::wlr_xdg_toplevel>());
                dealloc(self.role.cast(), Layout::new::<sys::wlr_xdg_surface>());
            }
        }
    }

    /// Icon, tag and description events for a toplevel this run never
    /// announced are dropped — including null payloads — while the same
    /// events for a tracked toplevel reach the handler.
    ///
    /// The tracked half is the non-vacuity guard: without it, a harness that
    /// never fires would pass the absence assertions for free.
    #[test]
    fn untracked_toplevel_icon_tag_and_description_are_dropped() {
        let _serialised = crate::id::id_test_lock();

        let mut state = Recorder::default();
        let p = &raw mut state;
        let scratch = ScratchUntrackedToplevel::new();
        let tag = std::ffi::CString::new("persist").expect("CString");
        let description = std::ffi::CString::new("readable").expect("CString");

        // SAFETY: `p` is a live, exclusively-derived pointer to `state` and no
        // reference to `state` exists; `scratch`, the event structs and the
        // strings all outlive the session, and the emissions run with no
        // handler on the stack, so each is delivered inline.
        unsafe {
            let runtime = Runtime::new().expect("runtime");
            let session = test_session(p, &runtime, deliver_all::<Recorder>);
            let session_ptr = &raw const session;

            // Null payloads drop before touching anything.
            drive_bare(
                session_ptr,
                on_toplevel_icon_changed::<Recorder>,
                std::ptr::null_mut(),
            );
            drive_bare(
                session_ptr,
                on_toplevel_tag_changed::<Recorder>,
                std::ptr::null_mut(),
            );
            drive_bare(
                session_ptr,
                on_toplevel_description_changed::<Recorder>,
                std::ptr::null_mut(),
            );

            // Events naming the id-less toplevel drop at the id lookup. The
            // icon is null so the handler would take the `None` arm, not the
            // `ref` call, had it got that far; the strings are valid so a
            // delivery would record them.
            let mut icon_ev = sys::wlr_xdg_toplevel_icon_manager_v1_set_icon_event {
                toplevel: scratch.toplevel,
                icon: std::ptr::null_mut(),
            };
            let mut tag_ev = sys::wlr_xdg_toplevel_tag_manager_v1_set_tag_event {
                toplevel: scratch.toplevel,
                tag: tag.as_ptr(),
            };
            let mut desc_ev = sys::wlr_xdg_toplevel_tag_manager_v1_set_description_event {
                toplevel: scratch.toplevel,
                description: description.as_ptr(),
            };
            drive_bare(
                session_ptr,
                on_toplevel_icon_changed::<Recorder>,
                (&raw mut icon_ev).cast(),
            );
            drive_bare(
                session_ptr,
                on_toplevel_tag_changed::<Recorder>,
                (&raw mut tag_ev).cast(),
            );
            drive_bare(
                session_ptr,
                on_toplevel_description_changed::<Recorder>,
                (&raw mut desc_ev).cast(),
            );
            assert!(
                state.toplevel_icons.is_empty()
                    && state.toplevel_tags.is_empty()
                    && state.toplevel_descriptions.is_empty(),
                "events for an untracked toplevel must deliver nothing"
            );

            // The same events for a tracked toplevel reach the handler, so the
            // absences above pin the drop rather than a dead harness.
            let id = scratch.track(&runtime);
            drive_bare(
                session_ptr,
                on_toplevel_icon_changed::<Recorder>,
                (&raw mut icon_ev).cast(),
            );
            drive_bare(
                session_ptr,
                on_toplevel_tag_changed::<Recorder>,
                (&raw mut tag_ev).cast(),
            );
            drive_bare(
                session_ptr,
                on_toplevel_description_changed::<Recorder>,
                (&raw mut desc_ev).cast(),
            );
            assert_eq!(state.toplevel_icons, vec![id], "icon must deliver");
            assert_eq!(
                state.toplevel_tags,
                vec![(id, Some("persist".to_string()))],
                "tag must deliver the copied string"
            );
            assert_eq!(
                state.toplevel_descriptions,
                vec![(id, Some("readable".to_string()))],
                "description must deliver the copied string"
            );
        }
    }

    /// A null `show_window_menu` payload delivers nothing, while a live one on
    /// the same listener delivers the position it carries.
    ///
    /// Delivery resolves nothing — the id rides the `Bound`, not the signal —
    /// so the harness proves the drop happened at emission, and the live half
    /// proves the harness itself fires.
    #[test]
    fn null_show_window_menu_delivers_nothing() {
        let _serialised = crate::id::id_test_lock();

        let mut state = Recorder::default();
        let p = &raw mut state;
        let id = ToplevelId::dangling_for_test();

        // SAFETY: `p` is a live, exclusively-derived pointer to `state` and no
        // reference to `state` exists; the event struct outlives the session,
        // and the emissions run with no handler on the stack, so each is
        // delivered inline.
        unsafe {
            let runtime = Runtime::new().expect("runtime");
            let session = test_session(p, &runtime, deliver_all::<Recorder>);
            let session_ptr = &raw const session;
            let mut h = Harness::new();
            let hp = &raw mut *h;

            // Declared after `session`, so it unlinks while the session it
            // names is still alive — the ordering `run` uses.
            let _reg = Registration::link_toplevel(
                &raw mut (*hp).signal,
                on_toplevel_request_show_window_menu::<Recorder>,
                session_ptr.cast::<()>(),
                std::ptr::null(),
                id,
            );

            sys::wl_signal_emit_mutable(&raw mut (*hp).signal, std::ptr::null_mut());
            assert!(
                state.window_menus.is_empty(),
                "a null menu payload must not fabricate a request at the origin"
            );

            // A fabricated (0, 0) would be a real position the client never
            // asked for; the live event carries an unmistakable one instead.
            let mut ev = sys::wlr_xdg_toplevel_show_window_menu_event {
                toplevel: std::ptr::null_mut(),
                seat: std::ptr::null_mut(),
                serial: 0,
                x: 30,
                y: 40,
            };
            sys::wl_signal_emit_mutable(&raw mut (*hp).signal, (&raw mut ev).cast());
            assert_eq!(
                state.window_menus,
                vec![(id, 30, 40)],
                "a live menu event must deliver the position it carries"
            );
        }
    }

    /// Null and null-child `new_subsurface` emissions are dropped.
    #[test]
    fn null_and_null_child_new_subsurface_are_dropped() {
        let _serialised = crate::id::id_test_lock();

        let mut state = Recorder::default();
        let p = &raw mut state;
        let parent = ScratchSurface::new_with_signals();
        // Only the `surface` field is ever read, so a zeroed stack value is a
        // faithful stand-in for a child-less emission and needs no allocation.
        let mut hollow = std::mem::MaybeUninit::<sys::wlr_subsurface>::zeroed();
        let hollow = hollow.as_mut_ptr();

        // SAFETY: `p` is a live, exclusively-derived pointer to `state` and no
        // reference to `state` exists; `parent` and `hollow` outlive the
        // session, and the emissions run with no handler on the stack, so each
        // is delivered inline.
        unsafe {
            let runtime = Runtime::new().expect("runtime");
            let session = test_session(p, &runtime, deliver_all::<Recorder>);
            let session_ptr = &raw const session;

            install_surface_listeners(session_ptr, parent.raw).expect("parent installed");

            sys::wl_signal_emit_mutable(
                &raw mut (*parent.raw).events.new_subsurface,
                std::ptr::null_mut(),
            );
            sys::wl_signal_emit_mutable(
                &raw mut (*parent.raw).events.new_subsurface,
                hollow.cast(),
            );

            assert!(
                state.subsurface_created.is_empty(),
                "a null payload and a null child must neither announce a subsurface"
            );
        }
    }

    /// A `SurfaceCommitted` that arrives after the surface's destroy was
    /// cleared is dropped at delivery: the runtime row is gone, so there is
    /// no object left to borrow.
    #[test]
    fn surface_committed_for_a_destroyed_id_is_dropped() {
        let _serialised = crate::id::id_test_lock();

        let mut state = Recorder::default();
        let p = &raw mut state;
        let scratch = ScratchSurface::new_with_signals();

        // SAFETY: `p` is a live, exclusively-derived pointer to `state` and no
        // reference to `state` exists; `scratch` and `runtime` outlive the
        // session. The destroy emission below runs with no handler on the
        // stack, so it is delivered inline.
        unsafe {
            let runtime = Runtime::new().expect("runtime");
            let session = test_session(p, &runtime, deliver_all::<Recorder>);
            let session_ptr = &raw const session;
            let surface = scratch.raw;

            let (id, _) = install_surface_listeners(session_ptr, surface).expect("installed");
            sys::wl_signal_emit_mutable(&raw mut (*surface).events.destroy, std::ptr::null_mut());
            assert_eq!(
                state.surface_destroyed,
                vec![id],
                "the destroy must have cleared the row first"
            );

            // A commit queued behind a running destroy handler would arrive
            // here, long after wlroots freed the surface; delivery must miss
            // rather than borrow freed memory.
            deliver_all(&session, &mut state, Event::SurfaceCommitted(id));
            assert!(
                state.surface_committed.is_empty(),
                "a commit for a destroyed id must be dropped, not delivered"
            );
        }
    }

    /// A null surface installs nothing.
    #[test]
    fn install_surface_listeners_on_null_returns_none() {
        let mut state = Recorder::default();
        let p = &raw mut state;

        // SAFETY: `p` is a live, exclusively-derived pointer to `state` and no
        // reference to `state` exists; `runtime` outlives the session.
        unsafe {
            let runtime = Runtime::new().expect("runtime");
            let session = test_session(p, &runtime, deliver_all::<Recorder>);
            let session_ptr = &raw const session;

            assert!(
                install_surface_listeners(session_ptr, std::ptr::null_mut()).is_none(),
                "a null surface must install no listeners"
            );
            assert!(
                session.surfaces.borrow().is_empty(),
                "and must leave no listener row behind"
            );
        }
    }

    /// Associate then dissociate tears the generic surface view down exactly
    /// once: one `SurfaceDestroyed`, an empty session row, and no second
    /// destroy when the surface's own destroy fires afterwards.
    ///
    /// No Xwayland binary is involved: the window is a zeroed
    /// `wlr_xwayland_surface` pointing at a scratch content surface, which is
    /// all either handler reads — and no scene either (`Runtime::new` has no
    /// bands, so node creation is skipped the way the production path skips
    /// it when graphics was never initialised).
    #[cfg(wlr_has_xwayland)]
    #[test]
    fn xwayland_dissociate_tears_the_surface_view_down_exactly_once() {
        let _serialised = crate::id::id_test_lock();

        let mut state = Recorder::default();
        let p = &raw mut state;
        let content = ScratchSurface::new_with_signals();
        let id = XwaylandSurfaceId::dangling_for_test();

        // SAFETY: `p` is a live, exclusively-derived pointer to `state` and no
        // reference to `state` exists; `content`, the window below and
        // `runtime` all outlive the session, and the emissions run with no
        // handler on the stack, so each is delivered inline.
        unsafe {
            let layout = Layout::new::<sys::wlr_xwayland_surface>();
            // SAFETY: the type is non-zero-sized, so `alloc_zeroed` returns
            // either null (checked) or a suitably aligned zeroed allocation.
            let window = alloc_zeroed(layout).cast::<sys::wlr_xwayland_surface>();
            assert!(!window.is_null(), "allocation failed");
            // The only window fields either handler reads: the content surface
            // pointer dissociate recovers the surface id from.
            (*window).surface = content.raw;

            let runtime = Runtime::new().expect("runtime");
            // SAFETY: `window` is a live, exclusively-owned allocation for the
            // rest of this block, so recording it names a live window.
            runtime.record_xwayland_surface(id, NonNull::new(window).expect("allocation failed"));
            let session = test_session(p, &runtime, deliver_all::<Recorder>);
            let session_ptr = &raw const session;

            // Drive a handler through its own signal, the way
            // `drive_output_config` does for the output-manager handlers.
            let drive_xwayland = |notify: sys::wl_notify_func_t| {
                let mut h = Harness::new();
                let hp = &raw mut *h;
                let _reg = Registration::link_xwayland(
                    &raw mut (*hp).signal,
                    notify,
                    session_ptr.cast::<()>(),
                    id,
                );
                sys::wl_signal_emit_mutable(&raw mut (*hp).signal, std::ptr::null_mut());
            };
            drive_xwayland(on_xwayland_surface_associate::<Recorder>);

            let surface_id = SurfaceId(
                find_surface_id(&raw const (*content.raw).addons)
                    .expect("associate must mint the content surface's id"),
            );
            assert!(
                session.surfaces.borrow().contains_key(&surface_id),
                "associate must install the generic surface view"
            );

            drive_xwayland(on_xwayland_surface_dissociate::<Recorder>);
            assert_eq!(
                state.surface_destroyed,
                vec![surface_id],
                "dissociate must tear the surface view down exactly once"
            );
            assert!(
                session.surfaces.borrow().is_empty(),
                "the listener row must be gone"
            );
            assert!(
                runtime.surface(surface_id).is_none(),
                "the runtime row must be gone"
            );

            // The surface's own destroy emission afterwards finds no listener
            // left to fire.
            sys::wl_signal_emit_mutable(
                &raw mut (*content.raw).events.destroy,
                std::ptr::null_mut(),
            );

            // And a stale destroy watch firing anyway — the emission the
            // unlink above can no longer produce, driven directly to pin the
            // gate — must not emit a second time either.
            let mut h = Harness::new();
            let hp = &raw mut *h;
            let stale = Registration::link_surface(
                &raw mut (*hp).signal,
                on_surface_destroy_generic::<Recorder>,
                session_ptr.cast::<()>(),
                surface_id,
            );
            on_surface_destroy_generic::<Recorder>(
                stale.listener_addr() as *mut sys::wl_listener,
                std::ptr::null_mut(),
            );
            drop(stale);

            assert_eq!(
                state.surface_destroyed,
                vec![surface_id],
                "no second destroy may follow the dissociate teardown"
            );

            runtime.forget_xwayland_surface(id);
            // SAFETY: allocated by `alloc_zeroed` with the matching layout
            // above, still exclusively owned, nothing else frees it.
            dealloc(window.cast(), layout);
        }
    }

    /// A handler state that records what it was told, and can be asked to
    /// destroy an output from inside `new_output`.
    #[derive(Default)]
    struct Recorder {
        new_outputs: Vec<OutputId>,
        names: Vec<Option<String>>,
        frames: Vec<OutputId>,
        destroyed: Vec<OutputId>,
        power_modes: Vec<(OutputId, PowerMode)>,

        /// Generic-surface deliveries, recorded by the five `ToplevelHandler`
        /// methods below so the surface-listener test can assert which events
        /// reached the handler through the full link → emit → deliver path.
        surface_committed: Vec<SurfaceId>,
        surface_mapped: Vec<SurfaceId>,
        surface_unmapped: Vec<SurfaceId>,
        surface_destroyed: Vec<SurfaceId>,
        subsurface_created: Vec<(SurfaceId, SurfaceId)>,

        /// Tag/description/icon deliveries, recorded so the negative tests can
        /// assert an untracked toplevel delivered nothing.
        toplevel_tags: Vec<(ToplevelId, Option<String>)>,
        toplevel_descriptions: Vec<(ToplevelId, Option<String>)>,
        toplevel_icons: Vec<ToplevelId>,

        /// Window-menu requests, recorded so the null-payload test can assert
        /// the absence of the call.
        window_menus: Vec<(ToplevelId, i32, i32)>,

        /// If set, `new_output` emits this output's `destroy` signal — standing
        /// in for wlroots destroying an output from underneath a handler, which
        /// is the case deferral exists for.
        destroy_from_new_output: Option<*mut sys::wlr_output>,

        /// Whether the output's `frame` listener had already been unlinked by
        /// the time that destroy emission returned.
        frame_unlinked_during_destroy: Option<bool>,
    }

    impl OutputHandler for Recorder {
        fn new_output(&mut self, output: &Output<'_>) {
            self.new_outputs.push(output.id());
            self.names.push(output.name());

            if let Some(out) = self.destroy_from_new_output.take() {
                // SAFETY: `out` is the live `ScratchOutput` the enclosing test
                // owns, and its `destroy` signal was initialised there. wlroots
                // passes the output as the destroy signal's data, so this
                // mirrors what it does. `on_output_destroy` unlinks itself from
                // this very list, which `wl_signal_emit_mutable` tolerates.
                unsafe {
                    sys::wl_signal_emit_mutable(&raw mut (*out).events.destroy, out.cast());
                    self.frame_unlinked_during_destroy =
                        Some(signal_is_empty(&raw mut (*out).events.frame));
                }
            }
        }

        fn frame(&mut self, output: &Output<'_>) {
            self.frames.push(output.id());
        }

        fn destroyed(&mut self, id: OutputId) {
            self.destroyed.push(id);
        }

        fn output_power_mode_requested(&mut self, output: OutputId, mode: PowerMode) {
            self.power_modes.push((output, mode));
        }
    }

    // The output-management `apply`/`test` handlers are generic over the full
    // `Handlers` bound (not just `OutputHandler`), so `Recorder` must satisfy
    // every handler trait to stand in for a real consumer there. All methods
    // are defaulted, so these are empty — except the five generic-surface
    // methods, which the surface-listener test needs to observe.
    impl crate::ToplevelHandler for Recorder {
        fn surface_committed(&mut self, surface: &Surface<'_>) {
            self.surface_committed.push(surface.id());
        }

        fn surface_mapped(&mut self, id: SurfaceId) {
            self.surface_mapped.push(id);
        }

        fn surface_unmapped(&mut self, id: SurfaceId) {
            self.surface_unmapped.push(id);
        }

        fn surface_destroyed(&mut self, id: SurfaceId) {
            self.surface_destroyed.push(id);
        }

        fn new_subsurface(&mut self, parent: SurfaceId, child: SurfaceId) {
            self.subsurface_created.push((parent, child));
        }

        fn toplevel_tag_changed(&mut self, toplevel: &Toplevel<'_>, tag: Option<&str>) {
            self.toplevel_tags
                .push((toplevel.id(), tag.map(str::to_string)));
        }

        fn toplevel_description_changed(
            &mut self,
            toplevel: &Toplevel<'_>,
            description: Option<&str>,
        ) {
            self.toplevel_descriptions
                .push((toplevel.id(), description.map(str::to_string)));
        }

        fn toplevel_icon_changed(&mut self, toplevel: &Toplevel<'_>, _icon: Option<ToplevelIcon>) {
            self.toplevel_icons.push(toplevel.id());
        }

        fn request_show_window_menu(&mut self, id: ToplevelId, x: i32, y: i32) {
            self.window_menus.push((id, x, y));
        }
    }
    impl crate::SeatHandler for Recorder {}
    impl crate::FdHandler for Recorder {}
    impl LoopHandler for Recorder {}

    /// Drive `on_new_output` for `output` exactly as wlroots would, then hand
    /// the resulting session and the output's new id to `body`.
    ///
    /// # Safety
    ///
    /// `state` and `output` must point at a live `Recorder` and a live
    /// `wlr_output` (addon set and both signals initialised) that outlive the
    /// call, and `state` must not be aliased by any live reference.
    unsafe fn announce(
        state: *mut Recorder,
        output: *mut sys::wlr_output,
        body: impl FnOnce(&Session<'_, Recorder>, OutputId),
    ) {
        // SAFETY: the caller's guarantees are what `Dispatcher::emit` and
        // `Registration::link` require. `session` is a local that never moves
        // after its address is taken, and the harness signal and its flag both
        // outlive the registration below. `Session<'_, Recorder>` is not
        // reachable from `Recorder`, so no reference to it can be live across
        // `emit`.
        unsafe {
            let runtime = Runtime::new().expect("runtime");
            let session = Session {
                dispatcher: Dispatcher::new(state),
                outputs: RefCell::new(HashMap::new()),
                toplevels: RefCell::new(HashMap::new()),
                decorations: RefCell::new(HashMap::new()),
                server_decorations: RefCell::new(HashMap::new()),
                layers: RefCell::new(HashMap::new()),
                popups: RefCell::new(HashMap::new()),
                surfaces: RefCell::new(HashMap::new()),
                inputs: RefCell::new(HashMap::new()),
                drags: RefCell::new(HashMap::new()),
                shortcuts_inhibitors: RefCell::new(HashMap::new()),
                tablet_tools: RefCell::new(HashMap::new()),
                session_locks: RefCell::new(HashMap::new()),
                lock_surfaces: RefCell::new(HashMap::new()),
                scene_buffers: RefCell::new(HashMap::new()),
                pointer_constraints: RefCell::new(HashMap::new()),
                #[cfg(wlr_has_xwayland)]
                xwayland_surfaces: RefCell::new(HashMap::new()),
                applied_heads: RefCell::new(VecDeque::new()),
                runtime: &runtime,
                deliver: deliver::<Recorder>,
            };
            let mut h = Harness::new();
            let hp = &raw mut *h;

            // Declared after `session`, so it unlinks while the session it
            // names is still alive — the ordering `run` uses.
            let _reg = Registration::link_bare(
                &raw mut (*hp).signal,
                on_new_output::<Recorder>,
                (&raw const session).cast::<()>(),
                &raw const (*hp).alive,
            );

            sys::wl_signal_emit_mutable(&raw mut (*hp).signal, output.cast());

            let id = find_id(&raw const (*output).addons)
                .map(OutputId)
                .expect("on_new_output must attach an id before announcing");
            body(&session, id);
        }
    }

    /// The announcement path end to end: an id is attached, the output is
    /// registered, both per-output listeners are linked, and the handler gets a
    /// working handle rather than the event being dropped.
    #[test]
    fn announcing_an_output_registers_it_and_delivers_a_handle() {
        let _serialised = crate::id::id_test_lock();

        let out = ScratchOutput::new();
        let mut state = Recorder::default();
        // One pointer, derived once and used throughout, so the intrusive
        // structures below keep a single provenance; see `dispatch::tests`.
        let p = &raw mut state;

        // SAFETY: `p` and `out.0` are live for the whole call and `state` is
        // reached only through `p` from here on.
        unsafe {
            announce(p, out.0, |session, id| {
                assert_eq!(
                    (*p).new_outputs,
                    vec![id],
                    "the handler must be told about the output, with the id \
                     that was attached to it"
                );
                assert_eq!(
                    (*p).names,
                    vec![None],
                    "the handle must be usable, not merely present"
                );
                assert_eq!(
                    session.outputs.borrow().get(&id).map(|entry| entry.raw),
                    Some(out.0),
                    "the id must resolve back to this output, or nothing \
                     deferred could ever be delivered"
                );
                assert!(
                    !signal_is_empty(&raw mut (*out.0).events.frame),
                    "the frame listener must be linked"
                );
                assert!(
                    !signal_is_empty(&raw mut (*out.0).events.destroy),
                    "the destroy listener must be linked"
                );
            });
        }
    }

    /// The frame path. wlroots' `frame` signal carries no data, so this also
    /// pins that the id comes from the listener rather than from the callback's
    /// arguments.
    #[test]
    fn a_frame_signal_reaches_the_frame_handler() {
        let _serialised = crate::id::id_test_lock();

        let out = ScratchOutput::new();
        let mut state = Recorder::default();
        let p = &raw mut state;

        // SAFETY: as above; the frame signal was initialised by `ScratchOutput`
        // and its only listener is the one `on_new_output` linked.
        unsafe {
            announce(p, out.0, |_session, id| {
                sys::wl_signal_emit_mutable(&raw mut (*out.0).events.frame, std::ptr::null_mut());
                assert_eq!(
                    (*p).frames,
                    vec![id],
                    "a frame must reach the handler, naming the output it is for"
                );
            });
        }
    }

    /// The property the whole deferral design rests on: an output is forgotten
    /// *during* its destroy emission, not when the resulting event is
    /// delivered.
    ///
    /// The two are indistinguishable when nothing is deferred, so this destroys
    /// the output from inside `new_output` — exactly the reentrant case — which
    /// queues `OutputDestroyed` behind the running handler. wlroots frees the
    /// output as soon as the emission returns, long before that queue drains,
    /// so an implementation that unregistered at delivery time would hold a
    /// pointer to freed memory in between. `frame_unlinked_during_destroy` is
    /// what tells the two apart: it reads the output's `frame` listener list
    /// the instant the emission returns, and it can only be empty if the
    /// registry entry — which owns that listener — was already gone.
    #[test]
    fn a_destroyed_output_is_forgotten_before_the_handler_is_told() {
        let _serialised = crate::id::id_test_lock();

        let out = ScratchOutput::new();
        let mut state = Recorder::default();
        let p = &raw mut state;

        // SAFETY: as above. The write goes through `p` rather than through
        // `state` so that deriving `p` stays the last thing to touch `state`.
        unsafe {
            (*p).destroy_from_new_output = Some(out.0);

            announce(p, out.0, |session, id| {
                assert_eq!(
                    (*p).frame_unlinked_during_destroy,
                    Some(true),
                    "the output must be unregistered synchronously, inside its \
                     destroy emission — wlroots frees it as soon as that \
                     returns"
                );
                assert!(
                    session.outputs.borrow().is_empty(),
                    "and the registry must be left with nothing to resolve"
                );
                assert_eq!(
                    (*p).destroyed,
                    vec![id],
                    "the handler is still told, by id, once the outer handler \
                     has returned"
                );
                assert_eq!(
                    (*p).new_outputs,
                    vec![id],
                    "and the announcement it was destroyed from arrived first"
                );
                assert!(
                    signal_is_empty(&raw mut (*out.0).events.destroy),
                    "the destroy listener must unlink itself too, since \
                     wlroots is about to free the list it is in"
                );
            });
        }
    }

    /// The other half of the same property: once the entry is gone, an event
    /// still naming it resolves to nothing and is dropped, rather than
    /// dereferencing a freed output or panicking out of a dispatch.
    #[test]
    fn an_event_for_an_unknown_output_is_dropped_rather_than_delivered() {
        let mut state = Recorder::default();
        let ghost = OutputId(u64::MAX);
        let runtime = Runtime::new().expect("runtime");
        let session: Session<'_, Recorder> = Session {
            // Never dereferenced: these tests call `deliver` directly and pass
            // the state alongside, rather than going through `emit`.
            dispatcher: Dispatcher::new(std::ptr::null_mut()),
            outputs: RefCell::new(HashMap::new()),
            toplevels: RefCell::new(HashMap::new()),
            decorations: RefCell::new(HashMap::new()),
            server_decorations: RefCell::new(HashMap::new()),
            layers: RefCell::new(HashMap::new()),
            popups: RefCell::new(HashMap::new()),
            surfaces: RefCell::new(HashMap::new()),
            inputs: RefCell::new(HashMap::new()),
            shortcuts_inhibitors: RefCell::new(HashMap::new()),
            tablet_tools: RefCell::new(HashMap::new()),
            session_locks: RefCell::new(HashMap::new()),
            lock_surfaces: RefCell::new(HashMap::new()),
            drags: RefCell::new(HashMap::new()),
            scene_buffers: RefCell::new(HashMap::new()),
            pointer_constraints: RefCell::new(HashMap::new()),
            #[cfg(wlr_has_xwayland)]
            xwayland_surfaces: RefCell::new(HashMap::new()),
            applied_heads: RefCell::new(VecDeque::new()),
            runtime: &runtime,
            deliver: deliver::<Recorder>,
        };

        deliver(&session, &mut state, Event::NewOutput(ghost));
        deliver(&session, &mut state, Event::OutputFrame(ghost));
        assert!(
            state.new_outputs.is_empty() && state.frames.is_empty(),
            "an event naming an output the registry has forgotten must be \
             dropped, since there is no object left to borrow"
        );

        deliver(&session, &mut state, Event::OutputDestroyed(ghost));
        assert_eq!(
            state.destroyed,
            vec![ghost],
            "destruction is the one event that needs no object, so it is \
             delivered even though the lookup would miss"
        );
    }

    /// The power-mode request path at the dispatch level: `deliver_all`
    /// hands the id plus the mode straight to the handler — no registry
    /// entry needed, since this event resolves nothing — while `deliver`
    /// (the `run` path) keeps dropping it, because `run` never registers a
    /// power manager and the event is unreachable there.
    ///
    /// Driving the real `wlr_output_power_v1_set_mode_event` C signal stays
    /// e2e-only (icedtea harness — no wlr milestone, the gap is environmental,
    /// not API): it needs a live power manager plus a client, which no
    /// in-crate harness provides.
    #[test]
    fn output_power_mode_requested_reaches_the_handler_through_deliver_all() {
        let mut state = Recorder::default();
        let id = OutputId(42);
        let runtime = Runtime::new().expect("runtime");
        let session: Session<'_, Recorder> = Session {
            // Never dereferenced: these tests call `deliver`/`deliver_all`
            // directly and pass the state alongside, rather than going
            // through `emit`.
            dispatcher: Dispatcher::new(std::ptr::null_mut()),
            outputs: RefCell::new(HashMap::new()),
            toplevels: RefCell::new(HashMap::new()),
            decorations: RefCell::new(HashMap::new()),
            server_decorations: RefCell::new(HashMap::new()),
            layers: RefCell::new(HashMap::new()),
            popups: RefCell::new(HashMap::new()),
            surfaces: RefCell::new(HashMap::new()),
            inputs: RefCell::new(HashMap::new()),
            shortcuts_inhibitors: RefCell::new(HashMap::new()),
            tablet_tools: RefCell::new(HashMap::new()),
            session_locks: RefCell::new(HashMap::new()),
            lock_surfaces: RefCell::new(HashMap::new()),
            drags: RefCell::new(HashMap::new()),
            scene_buffers: RefCell::new(HashMap::new()),
            pointer_constraints: RefCell::new(HashMap::new()),
            #[cfg(wlr_has_xwayland)]
            xwayland_surfaces: RefCell::new(HashMap::new()),
            applied_heads: RefCell::new(VecDeque::new()),
            runtime: &runtime,
            deliver: deliver::<Recorder>,
        };

        deliver_all(
            &session,
            &mut state,
            Event::OutputPowerModeRequested(id, PowerMode::On),
        );
        assert_eq!(
            state.power_modes,
            vec![(id, PowerMode::On)],
            "deliver_all must hand the requested id and mode to the handler"
        );

        deliver(
            &session,
            &mut state,
            Event::OutputPowerModeRequested(id, PowerMode::Off),
        );
        assert_eq!(
            state.power_modes,
            vec![(id, PowerMode::On)],
            "deliver must keep dropping the event: the run path never \
             registers a power manager, so it is unreachable there"
        );
    }

    /// Drive the output-management `apply`/`test` handler over a real
    /// `wlr_output_configuration_v1` carrying one head linked to `out`, exactly
    /// as wlroots emits it, then hand the session and recorder to `body` for
    /// assertions.
    ///
    /// `notify` selects the handler under test — [`on_output_manager_apply`]
    /// (the commit path) or [`on_output_manager_test`] (the pure-test path).
    /// `configure` fills in the linked head's requested state before emission.
    ///
    /// # Safety
    ///
    /// `out` must be a live scratch `wlr_output` (both signals and the addon
    /// set initialised) that outlives the call.
    unsafe fn drive_output_config(
        out: *mut sys::wlr_output,
        notify: sys::wl_notify_func_t,
        configure: impl FnOnce(*mut sys::wlr_output_configuration_head_v1),
        body: impl FnOnce(&Session<'_, Recorder>, *mut Recorder),
    ) {
        // SAFETY: mirrors `announce` — `p` is the single provenance for the
        // recorder, the session is a local whose address is taken and never
        // moved, and the harness signal plus its flag outlive the registration.
        unsafe {
            let mut state = Recorder::default();
            let p = &raw mut state;
            let runtime = Runtime::new().expect("runtime");
            let session = Session {
                dispatcher: Dispatcher::new(p),
                outputs: RefCell::new(HashMap::new()),
                toplevels: RefCell::new(HashMap::new()),
                decorations: RefCell::new(HashMap::new()),
                server_decorations: RefCell::new(HashMap::new()),
                layers: RefCell::new(HashMap::new()),
                popups: RefCell::new(HashMap::new()),
                surfaces: RefCell::new(HashMap::new()),
                inputs: RefCell::new(HashMap::new()),
                drags: RefCell::new(HashMap::new()),
                shortcuts_inhibitors: RefCell::new(HashMap::new()),
                tablet_tools: RefCell::new(HashMap::new()),
                session_locks: RefCell::new(HashMap::new()),
                lock_surfaces: RefCell::new(HashMap::new()),
                scene_buffers: RefCell::new(HashMap::new()),
                pointer_constraints: RefCell::new(HashMap::new()),
                #[cfg(wlr_has_xwayland)]
                xwayland_surfaces: RefCell::new(HashMap::new()),
                applied_heads: RefCell::new(VecDeque::new()),
                runtime: &runtime,
                deliver: deliver::<Recorder>,
            };
            let mut h = Harness::new();
            let hp = &raw mut *h;

            // Declared after `session` so it unlinks while the session it names
            // is still alive — the ordering `run` uses.
            let _reg = Registration::link_bare(
                &raw mut (*hp).signal,
                notify,
                (&raw const session).cast::<()>(),
                &raw const (*hp).alive,
            );

            // A real wlroots configuration with one head linked to `out` — the
            // exact object wlroots hands the `apply`/`test` signal.
            // `head_v1_create` pre-fills the head from `out` and links its
            // `output_destroy` listener into `out.events.destroy`; `configure`
            // then overrides the requested state.
            let config = sys::wlr_output_configuration_v1_create();
            assert!(!config.is_null(), "config allocation failed");
            let head = sys::wlr_output_configuration_head_v1_create(config, out);
            assert!(!head.is_null(), "head allocation failed");
            configure(head);

            assert!(
                !signal_is_empty(&raw mut (*out).events.destroy),
                "the config head must have linked its output_destroy listener \
                 into the output before emission"
            );

            // Emit exactly as wlroots does: the signal data is the config
            // pointer, which the handler now owns and must destroy.
            sys::wl_signal_emit_mutable(&raw mut (*hp).signal, config.cast());

            body(&session, p);
        }
    }

    /// A configuration whose single head cannot be applied takes the `failed`
    /// reply branch and tears everything down cleanly: no `AppliedHead` is
    /// queued, nothing is delivered to the handler, and the borrowed config —
    /// together with its head's `output_destroy` listener — is destroyed
    /// exactly once, leaving the output's `destroy` signal empty again.
    ///
    /// The head is enabled with a 0x0 custom mode, which wlroots' own
    /// `output_basic_test` rejects before it ever consults the output's
    /// backend `impl`, so the failure is deterministic without a real backend.
    ///
    /// Mutation-covering: pushing an `AppliedHead` on the failed path, skipping
    /// the `wlr_output_configuration_v1_destroy` call, or emitting
    /// `OutputConfigurationApplied` regardless of `all_ok` each fails an
    /// assertion here.
    #[test]
    fn a_failing_apply_replies_failed_queues_no_head_and_destroys_the_config() {
        let _serialised = crate::id::id_test_lock();
        let out = ScratchOutput::new();
        // SAFETY: `out.0` is a live scratch output that outlives the call.
        unsafe {
            drive_output_config(
                out.0,
                on_output_manager_apply::<Recorder>,
                |head| {
                    // `output_head_v1_state_apply` stages ENABLED|MODE from an
                    // enabled head with a null mode + 0x0 custom mode;
                    // `output_basic_test` then rejects the zero-sized mode.
                    (*head).state.enabled = true;
                    (*head).state.mode = std::ptr::null_mut();
                    (*head).state.custom_mode.width = 0;
                    (*head).state.custom_mode.height = 0;
                    // `wlr_output_state_set_scale` asserts scale > 0.
                    (*head).state.scale = 1.0;
                    (*head).state.transform = sys::wl_output_transform::WL_OUTPUT_TRANSFORM_NORMAL;
                },
                |session, p| {
                    assert!(
                        session.applied_heads.borrow().is_empty(),
                        "a failed apply must queue no AppliedHead"
                    );
                    assert!(
                        (*p).new_outputs.is_empty() && (*p).destroyed.is_empty(),
                        "a failed apply delivers no output event to the handler"
                    );
                    assert!(
                        signal_is_empty(&raw mut (*out.0).events.destroy),
                        "the config and its head must be destroyed exactly once, \
                         unlinking the head's output_destroy listener"
                    );
                },
            );
        }
    }

    /// The pure-`test` handler over a valid (disable) head takes the
    /// `succeeded` reply branch, queues no `AppliedHead` — only a committed
    /// *apply* produces one — and destroys the config exactly once.
    ///
    /// Disabling an output is always testable with no backend `impl`:
    /// `output_basic_test` passes and `wlr_output_test_state` returns true when
    /// `impl->test` is null, so the success is deterministic here too.
    ///
    /// The complement of the failed-apply test: together they pin the
    /// reply-once / destroy-once / no-stray-AppliedHead invariants on both
    /// branches, in-crate rather than only through the out-of-tree harness.
    /// (A *successful apply* producing a non-empty `AppliedHead` needs a real
    /// committable backend output and stays covered by that harness.)
    #[test]
    fn a_test_request_replies_succeeded_queues_no_head_and_destroys_the_config() {
        let _serialised = crate::id::id_test_lock();
        let out = ScratchOutput::new();
        // A zeroed `wlr_output_impl` — every function pointer `None` — is all
        // `wlr_output_test_state` needs on the success path: `output_basic_test`
        // passes for a disable, then `if (!output->impl->test) return true`
        // reads a *non-null* impl whose `test` is null and returns true. A null
        // `impl` (the scratch default) would dereference through it and crash.
        // SAFETY: `wlr_output_impl` is function pointers (`Option`, null-valid)
        // and a `name` pointer (null-valid), so all-zero is a valid value; the
        // local outlives the `drive_output_config` call below.
        let output_impl: sys::wlr_output_impl = unsafe { std::mem::zeroed() };
        // SAFETY: `out.0` is a live scratch output that outlives the call.
        unsafe {
            (*out.0).impl_ = &raw const output_impl;
            drive_output_config(
                out.0,
                on_output_manager_test::<Recorder>,
                |head| {
                    (*head).state.enabled = false;
                },
                |session, p| {
                    assert!(
                        session.applied_heads.borrow().is_empty(),
                        "the test path never queues an AppliedHead"
                    );
                    assert!(
                        (*p).new_outputs.is_empty() && (*p).destroyed.is_empty(),
                        "the test path delivers no output event"
                    );
                    assert!(
                        signal_is_empty(&raw mut (*out.0).events.destroy),
                        "the config and its head must be destroyed exactly once"
                    );
                },
            );
        }
    }

    /// Pins the `wl_seat.capability` bit values this module's own doc
    /// comment claims are core-Wayland-protocol-stable, per `wayland.xml`'s
    /// `wl_seat::capability` enum (`pointer = 1`, `keyboard = 2`, `touch =
    /// 4`) — checked here rather than trusted from that comment alone, the
    /// same reasoning `seat.rs`'s `modifier_bit_values_match_wlroots_headers`
    /// already applies to the `wlr_keyboard_modifier` bits.
    #[test]
    fn capability_bits_match_the_wayland_protocol() {
        assert_eq!(WL_SEAT_CAPABILITY_POINTER, 1);
        assert_eq!(WL_SEAT_CAPABILITY_KEYBOARD, 2);
        assert_eq!(WL_SEAT_CAPABILITY_TOUCH, 4);
    }

    /// [`Runtime::enable_test_touch`] must make a seat that already exists
    /// start advertising the touch capability immediately, not only on the
    /// next unrelated device add/remove — this is what
    /// `crates/wlr/tests/seat.rs` cannot observe itself, since `wlr_seat` and
    /// its `capabilities` field are not part of this crate's public surface.
    /// Reads `wlr_seat.capabilities` directly, the same field
    /// `wlr_seat_set_capabilities` writes, so this exercises exactly what
    /// `update_seat_capabilities` does rather than this crate's own
    /// bookkeeping of it.
    #[test]
    fn enable_test_touch_sets_the_capability_bit_immediately() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = crate::Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");

        let seat = runtime.seat_ptr().expect("seat was just created");
        // SAFETY: `seat` is this runtime's own live seat, just created above.
        assert_eq!(
            unsafe { (*seat.as_ptr()).capabilities } & WL_SEAT_CAPABILITY_TOUCH,
            0,
            "a fresh seat with no devices and no enable_test_touch call must \
             not advertise touch"
        );

        runtime.enable_test_touch();

        // SAFETY: same seat, still live.
        assert_eq!(
            unsafe { (*seat.as_ptr()).capabilities } & WL_SEAT_CAPABILITY_TOUCH,
            WL_SEAT_CAPABILITY_TOUCH,
            "enable_test_touch must set the touch bit without waiting for a \
             device add/remove to trigger the next recompute"
        );
    }

    /// Reproduces, at the smallest possible scale and with no `Session`,
    /// `Backend` or `Display` involved, the exact mechanism
    /// `on_input_destroy` relies on to keep a hot-unplug from aborting the
    /// process.
    ///
    /// wlroots' own `wlr_keyboard_finish` (confirmed against wlroots 0.20's
    /// `types/wlr_keyboard.c`) does, in order: emit `kb->base.events.destroy`
    /// (via `wlr_input_device_finish`), assert that signal's listener list is
    /// now empty, then assert `kb->events.key`/`.modifiers`/`.keymap`/
    /// `.repeat_info`'s listener lists are all empty too — with nothing in
    /// between the emission and those asserts that could unlink anything on
    /// our behalf. A destroy watch that only records the death (clears a
    /// flag) leaves every one of those lists non-empty and every assert
    /// fires, aborting the process — there is no way for a test to catch
    /// that and report a clean failure; the symptom is the test binary
    /// itself dying, which is exactly what a real hot-unplug or VT switch
    /// would do to a compositor built the same way.
    ///
    /// This test builds a bare `wlr_keyboard` with `wlr_keyboard_init` (no
    /// backend needed — it only initialises the struct and its own
    /// signals), links `key` and `modifiers` listeners the way `on_new_input`
    /// does, and links a destroy watch that removes and drops all three
    /// `Registration`s — itself included — synchronously, from inside the
    /// destroy emission, exactly as `on_input_destroy` does for a real
    /// device. If that is sufficient, `wlr_keyboard_finish` returns
    /// normally and this test passes; if it is not, the process aborts and
    /// no assertion in this function is ever reached.
    #[test]
    fn a_synchronous_destroy_watch_satisfies_wlroots_finish_asserts() {
        /// What the destroy watch reaches through `Bound::session` to unlink
        /// every registration on this keyboard — itself included, the same
        /// way `on_input_destroy` drops the `InputDevice` entry that owns
        /// its own `_destroy` registration.
        struct KbRegistrations {
            key: Option<Registration>,
            modifiers: Option<Registration>,
            destroy: Option<Registration>,
        }

        unsafe extern "C" fn on_kb_destroy(l: *mut sys::wl_listener, _data: *mut std::ffi::c_void) {
            // SAFETY: linked below into `kb.base.events.destroy`, whose
            // `session` is the `*const RefCell<KbRegistrations>` set up
            // before `wlr_keyboard_finish` is called.
            unsafe {
                let bound = bound_of(l);
                let regs = (*bound).session.cast::<RefCell<KbRegistrations>>();
                let mut regs = (*regs).borrow_mut();
                // Dropping each `Registration` unlinks it. `destroy` last,
                // and its drop is unlinking the very listener this callback
                // is running through — sound because `wl_signal_emit_mutable`
                // has already advanced its cursor past it before calling us,
                // the same idiom `on_toplevel_destroy`/`on_output_destroy`/
                // `on_input_destroy` all rely on elsewhere in this file.
                regs.key.take();
                regs.modifiers.take();
                regs.destroy.take();
            }
        }

        // SAFETY: `kb` is exclusively owned by this test and never moves
        // again after this point; `wlr_keyboard_init` fully overwrites it
        // (`*kb = (struct wlr_keyboard){ .. }` in wlroots' own source), so
        // the zeroed value handed in is never read before being replaced.
        let mut kb: sys::wlr_keyboard = unsafe { std::mem::zeroed() };
        let kb_impl = sys::wlr_keyboard_impl {
            name: c"test-keyboard".as_ptr(),
            led_update: None,
        };
        // SAFETY: `kb` and `kb_impl` are both live, exclusively-owned locals
        // for the rest of this function.
        unsafe { sys::wlr_keyboard_init(&raw mut kb, &raw const kb_impl, c"test".as_ptr()) };

        let regs = RefCell::new(KbRegistrations {
            key: None,
            modifiers: None,
            destroy: None,
        });
        let regs_ptr = (&raw const regs).cast::<()>();

        // SAFETY: `kb.events.key`/`.modifiers` are initialised by
        // `wlr_keyboard_init` above and live for the rest of this function;
        // `noop` matches every registration's `S`-free signature (there is
        // no `Session<S>` in this test at all, so `session` is null for
        // these two — `noop` never reads it).
        let key = unsafe {
            Registration::link_bare(
                &raw mut kb.events.key,
                noop,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        let modifiers = unsafe {
            Registration::link_bare(
                &raw mut kb.events.modifiers,
                noop,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        // SAFETY: `kb.base.events.destroy` is initialised by
        // `wlr_input_device_init` (called from `wlr_keyboard_init` above)
        // and live for the rest of this function; `regs_ptr` outlives the
        // registration (it is a local that is not dropped until after
        // `wlr_keyboard_finish` returns, below).
        let destroy = unsafe {
            Registration::link_bare(
                &raw mut kb.base.events.destroy,
                on_kb_destroy,
                regs_ptr,
                std::ptr::null(),
            )
        };

        {
            let mut regs = regs.borrow_mut();
            regs.key = Some(key);
            regs.modifiers = Some(modifiers);
            regs.destroy = Some(destroy);
        }

        // The whole point: if `on_kb_destroy` did not unlink synchronously,
        // this call aborts the process (via wlroots' own `assert`) and
        // nothing after it ever runs.
        //
        // SAFETY: `kb` is fully initialised and has no pressed keys
        // (`num_keycodes` is 0, so `wlr_keyboard_finish`'s "release pressed
        // keys" loop is a no-op and never touches a seat), and nothing else
        // holds a reference to it.
        unsafe { sys::wlr_keyboard_finish(&raw mut kb) };

        // Reaching this line at all is the proof. The registrations were
        // already taken (and so already dropped/unlinked) by `on_kb_destroy`
        // during the call above; asserting that here is a belt-and-braces
        // check on this test's own setup, not part of what's being proven.
        assert!(regs.borrow().key.is_none());
        assert!(regs.borrow().modifiers.is_none());
        assert!(regs.borrow().destroy.is_none());
    }

    /// The `events.lost` plumbing, end to end: wlroots emits the signal, the
    /// per-run listener turns it into an [`Event`], and `deliver_all` calls the
    /// handler.
    ///
    /// The emission is this test's own, because a GPU reset cannot be provoked
    /// on the headless backend (and the pixman renderer never emits `lost` at
    /// all). What is being tested is everything *after* the signal fires, which
    /// is the part this crate wrote — the signal itself is wlroots'.
    #[test]
    fn a_lost_renderer_reaches_the_output_handler() {
        struct Recorder {
            runtime: Runtime,
            emitted: bool,
            lost: u32,
            turns: u32,
        }

        impl OutputHandler for Recorder {
            fn new_output(&mut self, _output: &crate::Output<'_>) {
                if self.emitted {
                    return;
                }
                self.emitted = true;
                let Some(renderer) = self.runtime.renderer_ptr() else {
                    return;
                };
                // SAFETY: `init_graphics` created this renderer and nothing
                // destroys it, so `events.lost` is an initialised signal on a
                // live object. wlroots passes the renderer itself as the
                // signal's data; `on_renderer_lost` deliberately does not read
                // it, and no other listener is linked into this signal here.
                // Emitting from inside a handler is the reentrant case on
                // purpose: the event is queued and drained once this returns.
                unsafe {
                    sys::wl_signal_emit_mutable(
                        &raw mut (*renderer.as_ptr()).events.lost,
                        renderer.as_ptr().cast(),
                    );
                }
            }

            fn renderer_lost(&mut self, _rt: &Runtime) {
                self.lost += 1;
            }
        }

        impl crate::ToplevelHandler for Recorder {}
        impl crate::SeatHandler for Recorder {}
        impl crate::FdHandler for Recorder {}

        impl crate::LoopHandler for Recorder {
            fn should_stop(&mut self) -> bool {
                self.turns += 1;
                self.turns >= 4
            }
        }

        let _guard = crate::test_support::test_display_guard();
        crate::interest::tests::headless_env();
        let display = Display::new().expect("display");
        let backend = Backend::autocreate(&display.event_loop()).expect("backend");
        let runtime = Runtime::new().expect("runtime");
        runtime
            .init_graphics(&display, &backend)
            .expect("init_graphics");

        let mut app = Recorder {
            runtime: runtime.clone(),
            emitted: false,
            lost: 0,
            turns: 0,
        };
        backend
            .run_all(&display, &mut app, &runtime, Until::Turns(4))
            .expect("run_all");

        assert!(app.emitted, "the headless backend announces an output");
        assert_eq!(
            app.lost, 1,
            "the lost signal reached the handler exactly once"
        );
    }

    /// The cursor-shape focus gate, in isolation.
    ///
    /// `shape_request_is_focused` reads exactly two pointer fields and
    /// compares them, so a zeroed scratch `wlr_seat` with
    /// `pointer_state.focused_client` written by hand exercises the real
    /// code path — no display, no client and no protocol object needed.
    /// Allocated rather than `mem::zeroed`-ed for the reason
    /// `ScratchOutput`'s own doc gives: `wlr_seat` embeds `wl_listener`s.
    struct ScratchSeat(*mut sys::wlr_seat);

    impl ScratchSeat {
        fn new() -> Self {
            let layout = Layout::new::<sys::wlr_seat>();
            // SAFETY: `wlr_seat` has fields, so the layout is non-zero-sized
            // and `alloc_zeroed` returns either null (checked) or a suitably
            // aligned, zeroed allocation of exactly that size. Nothing here
            // initialises a signal or a list, because the function under
            // test reads neither.
            let ptr = unsafe { alloc_zeroed(layout) }.cast::<sys::wlr_seat>();
            assert!(!ptr.is_null(), "allocation failed");
            Self(ptr)
        }

        /// Plant `pointer_state.focused_client`.
        fn focus(&self, client: *mut sys::wlr_seat_client) {
            // SAFETY: `self.0` is a live, exclusively-owned allocation sized
            // for a whole `wlr_seat`, so this field is in bounds; the value
            // written is a plain pointer, never dereferenced by anything in
            // this test.
            unsafe { (*self.0).pointer_state.focused_client = client };
        }
    }

    impl Drop for ScratchSeat {
        fn drop(&mut self) {
            // SAFETY: allocated by `alloc_zeroed` with this same layout in
            // `new`, and not used again after this point. Nothing was
            // initialised, so nothing needs finishing.
            unsafe { dealloc(self.0.cast::<u8>(), Layout::new::<sys::wlr_seat>()) };
        }
    }

    /// Two distinct, never-dereferenced `wlr_seat_client` addresses.
    fn scratch_clients() -> (*mut sys::wlr_seat_client, *mut sys::wlr_seat_client) {
        let a = std::ptr::NonNull::<sys::wlr_seat_client>::dangling().as_ptr();
        // `dangling()` is the alignment, so `+1` is a different address with
        // the same alignment. Neither is ever read.
        (a, a.wrapping_add(1))
    }

    #[test]
    fn the_pointer_focused_client_may_name_the_cursor() {
        let seat = ScratchSeat::new();
        let (focused, _other) = scratch_clients();
        seat.focus(focused);
        // SAFETY: `seat.0` points at a live scratch `wlr_seat`.
        assert!(unsafe { shape_request_is_focused(seat.0, focused) });
    }

    /// The whole point of the gate: any *other* client — including a
    /// surfaceless daemon that merely bound the cursor-shape global — must
    /// not be able to name the shared cursor image.
    #[test]
    fn an_unfocused_client_may_not_name_the_cursor() {
        let seat = ScratchSeat::new();
        let (focused, other) = scratch_clients();
        seat.focus(focused);
        // SAFETY: as above.
        assert!(!unsafe { shape_request_is_focused(seat.0, other) });
    }

    /// "Nobody has pointer focus" must not read as "everybody does": a null
    /// `focused_client` compared against a null `seat_client` would be equal
    /// without the explicit null check.
    #[test]
    fn nothing_is_entitled_when_no_client_holds_pointer_focus() {
        let seat = ScratchSeat::new();
        let (client, _other) = scratch_clients();
        // `focused_client` is still the zeroed null from `alloc_zeroed`.
        // SAFETY: as above.
        assert!(!unsafe { shape_request_is_focused(seat.0, client) });
        // SAFETY: as above; `seat_client` is only compared, never read.
        assert!(!unsafe { shape_request_is_focused(seat.0, std::ptr::null_mut()) });
    }
}

#[cfg(test)]
mod implicit_grab_tests {
    use super::*;

    /// A grab anchored at layout `(lx, ly)` reporting surface-local
    /// `(sx, sy)` there.
    fn grab(lx: f64, ly: f64, sx: f64, sy: f64) -> PointerGrab {
        PointerGrab {
            surface: std::ptr::dangling_mut(),
            ref_lx: lx,
            ref_ly: ly,
            ref_sx: sx,
            ref_sy: sy,
            opened_for: None,
        }
    }

    #[test]
    fn the_grab_reports_the_anchor_coordinates_at_the_anchor() {
        assert_eq!(
            grab(100.0, 50.0, 8.0, 4.0).surface_coords(100.0, 50.0),
            (8.0, 4.0)
        );
    }

    /// The whole point of the delta model: the cursor leaving the surface
    /// keeps reporting, at coordinates that run past the surface's own
    /// extent rather than clamping to its edge.
    #[test]
    fn the_grab_carries_the_cursor_delta_past_the_surface_edge() {
        let g = grab(100.0, 50.0, 8.0, 4.0);
        assert_eq!(g.surface_coords(340.0, 50.0), (248.0, 4.0));
        assert_eq!(g.surface_coords(100.0, 250.0), (8.0, 204.0));
        // Negative, too: a cursor dragged above and left of the surface.
        assert_eq!(g.surface_coords(60.0, 20.0), (-32.0, -26.0));
    }

    /// Sub-pixel cursor positions pass through untouched — the surface-local
    /// coordinates a `wl_pointer.motion` carries are fixed-point, and
    /// rounding them here would lose precision wlroots is about to encode
    /// properly.
    #[test]
    fn the_grab_preserves_sub_pixel_deltas() {
        let (sx, sy) = grab(10.0, 10.0, 0.0, 0.0).surface_coords(10.5, 11.25);
        assert_eq!((sx, sy), (0.5, 1.25));
    }

    #[test]
    fn a_held_grab_on_its_own_focused_surface_applies() {
        assert!(grab_still_applies(false, 1, true));
        assert!(grab_still_applies(false, 3, true));
    }

    /// The ABA guard: a drag starting mid-chord drops the implicit grab
    /// outright. Merely
    /// bypassing it would leave a recorded surface address that a later
    /// allocation could hand back, letting a surface the user never
    /// pressed compare equal to the grab.
    #[test]
    fn a_drag_drops_the_implicit_grab() {
        assert!(!grab_still_applies(true, 1, true));
        // ...even with everything else still nominally in order.
        assert!(!grab_still_applies(true, 3, true));
    }

    #[test]
    fn a_grab_with_nothing_held_no_longer_applies() {
        assert!(!grab_still_applies(false, 0, true));
    }

    /// Focus null (wlroots nulls it when the focused surface is destroyed)
    /// or moved elsewhere: the record no longer describes reality.
    #[test]
    fn a_grab_whose_surface_lost_focus_no_longer_applies() {
        assert!(!grab_still_applies(false, 1, false));
    }

    #[test]
    fn the_first_press_of_a_chord_begins_the_grab() {
        assert_eq!(button_action(true, 0), ButtonAction::Begin);
    }

    #[test]
    fn a_further_press_while_held_leaves_the_grab_alone() {
        assert_eq!(button_action(true, 1), ButtonAction::Hold);
        assert_eq!(button_action(true, 3), ButtonAction::Hold);
    }

    #[test]
    fn the_last_release_of_a_chord_ends_the_grab() {
        assert_eq!(button_action(false, 1), ButtonAction::End);
    }

    #[test]
    fn a_release_with_others_still_held_leaves_the_grab_alone() {
        assert_eq!(button_action(false, 2), ButtonAction::Hold);
    }

    /// A release wlroots never saw a press for must still end the grab:
    /// classifying it as `Hold` would leave a grab nothing ever clears,
    /// which is a wedged pointer for the rest of the session.
    #[test]
    fn a_release_with_nothing_held_ends_the_grab() {
        assert_eq!(button_action(false, 0), ButtonAction::End);
    }
}

#[cfg(test)]
mod popup_bound_tests {
    use super::*;

    /// The kind a `new_popup` listener carries is what decides the parent
    /// kind, because the signal's own `data` cannot: a layer-shell popup's
    /// `popup->parent` is NULL at announcement time. This pins the mapping
    /// `on_new_popup` performs, without needing a live signal to fire.
    fn parent_from_kind(kind: &BoundKind) -> Option<PopupParent> {
        popup_parent_from_slots(kind)
    }

    #[test]
    fn a_toplevel_kind_names_a_toplevel_parent() {
        let t = ToplevelId::dangling_for_test();
        assert_eq!(
            parent_from_kind(&BoundKind::Toplevel(t)),
            Some(PopupParent::Toplevel(t))
        );
    }

    #[test]
    fn a_layer_kind_names_a_layer_parent() {
        let l = LayerSurfaceId::dangling_for_test();
        assert_eq!(
            parent_from_kind(&BoundKind::Layer(l)),
            Some(PopupParent::Layer(l))
        );
    }

    #[test]
    fn a_popup_kind_names_a_nested_parent() {
        let p = PopupId::dangling_for_test();
        assert_eq!(
            parent_from_kind(&BoundKind::Popup(p)),
            Some(PopupParent::Popup(p))
        );
    }

    /// A `Bound` whose kind names no parent cannot have come from any of the
    /// three sites `on_new_popup` is linked at. Returning `None` (and so
    /// dropping the announcement) rather than guessing is the only safe
    /// answer: guessing would attach a popup to the wrong window, and
    /// `unreachable!()` is forbidden here because this runs under an
    /// `extern "C"` frame where a panic aborts the process.
    #[test]
    fn a_bare_kind_resolves_to_nothing_rather_than_guessing() {
        assert_eq!(parent_from_kind(&BoundKind::Bare), None);
    }

    /// `toplevel_id_of_surface` must not hand back a `ToplevelId` for a surface
    /// that is actually a popup's. Both id kinds come from one counter, so they
    /// never collide — but before the role check they were freely
    /// *mislabelled*, and every caller's safety rested on the table miss that
    /// followed rather than on the id being right.
    ///
    /// A real `wlr_surface` cannot be built here (it needs a compositor), so
    /// this exercises the decision function the callback delegates to, with the
    /// role probe's answer supplied directly.
    #[test]
    fn a_surface_that_is_a_popup_yields_no_toplevel_id() {
        let id = ToplevelId::dangling_for_test();
        assert_eq!(toplevel_id_if_not_a_popup(Some(id), false), Some(id));
        assert_eq!(toplevel_id_if_not_a_popup(Some(id), true), None);
        assert_eq!(toplevel_id_if_not_a_popup(None, false), None);
        assert_eq!(toplevel_id_if_not_a_popup(None, true), None);
    }
}

#[cfg(test)]
mod axis_delivery_tests {
    use super::*;

    /// Records what `SeatHandler::pointer_axis` was called with. Every other
    /// handler method is defaulted, so the empty impls below are the whole
    /// `Handlers` bound `deliver_all` needs.
    #[derive(Default)]
    struct Recorder {
        seen: Vec<(f64, f64, PointerAxis, f64, i32, AxisSource, u32)>,
        pads: Vec<crate::TabletPadId>,
    }

    impl OutputHandler for Recorder {}
    impl crate::ToplevelHandler for Recorder {}
    impl crate::FdHandler for Recorder {}
    impl LoopHandler for Recorder {}

    impl crate::SeatHandler for Recorder {
        fn pointer_axis(
            &mut self,
            x: f64,
            y: f64,
            axis: PointerAxis,
            delta: f64,
            delta_discrete: i32,
            source: AxisSource,
            time_msec: u32,
        ) {
            self.seen
                .push((x, y, axis, delta, delta_discrete, source, time_msec));
        }

        fn tablet_pad_event(&mut self, id: crate::TabletPadId) {
            self.pads.push(id);
        }
    }

    /// A hardware tool destroyed without its device going away (upstream
    /// drops non-unique tools on proximity-out) must stop resolving: the
    /// `events.destroy` emission has to evict exactly that tool's address,
    /// so a later tool allocated at the same address is tracked fresh
    /// instead of hitting the stale entry and skipping its v2 creation.
    #[test]
    fn emitting_tool_destroy_evicts_that_tool_only() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let runtime = Runtime::new().expect("runtime");
        let session = test_session(&runtime, deliver_all::<Recorder>);

        // Scratch hardware tools plus the tablet announcing them. Zeroed
        // heap memory (`alloc_zeroed`, never materialised as a value —
        // these structs embed listeners whose bare function pointers are UB
        // to zero-materialise, for the reason `ScratchOutput` documents):
        // only `events.destroy` is ever touched, and it is initialised
        // below. The allocations never move after `wl_signal_init` makes
        // each head point at itself, and live until the `dealloc`s at the
        // end of this test.
        // SAFETY: each layout is non-zero-sized, so `alloc_zeroed` returns
        // either null (checked below) or a suitably aligned, zeroed
        // allocation of exactly that size.
        let tool_a = unsafe { alloc_zeroed(Layout::new::<sys::wlr_tablet_tool>()) }
            .cast::<sys::wlr_tablet_tool>();
        let tool_b = unsafe { alloc_zeroed(Layout::new::<sys::wlr_tablet_tool>()) }
            .cast::<sys::wlr_tablet_tool>();
        let tablet =
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_tablet>()) }.cast::<sys::wlr_tablet>();
        assert!(
            !tool_a.is_null() && !tool_b.is_null() && !tablet.is_null(),
            "allocation failed"
        );
        // SAFETY: non-null per the assert above; `wl_signal_init` writes
        // only the list heads it owns, through raw pointers — no reference
        // is ever formed — and the allocations do not move afterwards.
        unsafe {
            sys::wl_signal_init(&raw mut (*tool_a).events.destroy);
            sys::wl_signal_init(&raw mut (*tool_b).events.destroy);
        }
        // SAFETY: non-null per the assert above; no reference is ever
        // formed through these pointers.
        let (tool_a_nn, tool_b_nn, tablet_nn) = unsafe {
            (
                NonNull::new_unchecked(tool_a),
                NonNull::new_unchecked(tool_b),
                NonNull::new_unchecked(tablet),
            )
        };
        // Raw pointers for the signal data and the lookups below; the
        // allocations above keep them alive past the session at the bottom
        // of this test.
        let (tool_a_ptr, tool_b_ptr) = (tool_a_nn.as_ptr(), tool_b_nn.as_ptr());

        // SAFETY: `session` outlives the calls and the emission; both tools
        // and the tablet are live boxes that outlive the session's use of
        // them; no `&mut Recorder` is live (the dispatcher holds null).
        unsafe {
            track_tablet_tool(&session, tool_a_nn, tablet_nn);
            track_tablet_tool(&session, tool_b_nn, tablet_nn);
        }
        assert_eq!(runtime.rt_debug_tablet_tool_count(), 2);
        // SAFETY: fabricated tools are live; addresses compared, never
        // dereferenced.
        unsafe {
            assert!(runtime.try_tablet_tool(tool_a_ptr).is_some());
            assert!(runtime.try_tablet_tool(tool_b_ptr).is_some());
        }

        // wlroots emits destroy with the tool as data — mirror it. This is
        // the emission the fix wires the eviction to.
        // SAFETY: as above; the linked destroy listener unlinks itself from
        // this very list, which `wl_signal_emit_mutable` tolerates.
        unsafe {
            sys::wl_signal_emit_mutable(&raw mut (*tool_a).events.destroy, tool_a_ptr.cast());
        }

        assert_eq!(
            runtime.rt_debug_tablet_tool_count(),
            1,
            "destroy must evict exactly the destroyed tool"
        );
        // SAFETY: as above.
        unsafe {
            assert!(
                runtime.try_tablet_tool(tool_a_ptr).is_none(),
                "the destroyed address must miss"
            );
            assert!(
                runtime.try_tablet_tool(tool_b_ptr).is_some(),
                "the surviving tool must keep resolving"
            );
        }
        assert_eq!(
            session.tablet_tools.borrow().len(),
            1,
            "the destroyed tool's listener must be unlinked with it"
        );

        // Address reuse: tracking the same address again must record fresh
        // rather than early-return on a stale entry (which skipped v2
        // creation for the new tool).
        // SAFETY: as above.
        unsafe {
            track_tablet_tool(&session, tool_a_nn, tablet_nn);
        }
        assert_eq!(runtime.rt_debug_tablet_tool_count(), 2);
        // SAFETY: as above.
        unsafe {
            assert!(runtime.try_tablet_tool(tool_a_ptr).is_some());
        }

        // SAFETY: the test ends here — the runtime (and its tables) drops
        // with it, so nothing resolves to these allocations past this
        // point; same layouts as allocated.
        unsafe {
            dealloc(tool_a.cast(), Layout::new::<sys::wlr_tablet_tool>());
            dealloc(tool_b.cast(), Layout::new::<sys::wlr_tablet_tool>());
            dealloc(tablet.cast(), Layout::new::<sys::wlr_tablet>());
        }
    }

    /// Tracking the same hardware tool twice returns the same id and links
    /// a single destroy listener; sweeping one tablet device evicts only
    /// the tools it announced, with their session listeners.
    #[test]
    fn tablet_tool_tracking_is_idempotent_and_swept_per_tablet() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let runtime = Runtime::new().expect("runtime");
        let session = test_session(&runtime, deliver_all::<Recorder>);

        // Three scratch tools across two scratch tablets. `alloc_zeroed`
        // for the reason the destroy test above documents; only each
        // tool's `events.destroy` is initialised, for the
        // `track_tablet_tool` link. The tablets are only ever compared.
        // SAFETY: each layout is non-zero-sized; null-checked below.
        let alloc_tool = || {
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_tablet_tool>()) }
                .cast::<sys::wlr_tablet_tool>()
        };
        let t1 = alloc_tool();
        let t2 = alloc_tool();
        let t3 = alloc_tool();
        let tablet_a =
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_tablet>()) }.cast::<sys::wlr_tablet>();
        let tablet_b =
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_tablet>()) }.cast::<sys::wlr_tablet>();
        assert!(
            !t1.is_null() && !t2.is_null() && !t3.is_null(),
            "allocation failed"
        );
        assert!(
            !tablet_a.is_null() && !tablet_b.is_null(),
            "allocation failed"
        );
        // SAFETY: non-null per the asserts; `wl_signal_init` writes only
        // the list heads it owns, through raw pointers.
        unsafe {
            sys::wl_signal_init(&raw mut (*t1).events.destroy);
            sys::wl_signal_init(&raw mut (*t2).events.destroy);
            sys::wl_signal_init(&raw mut (*t3).events.destroy);
        }
        // SAFETY: non-null per the asserts; no reference is ever formed.
        let (t1_nn, t2_nn, t3_nn, tablet_a_nn, tablet_b_nn) = unsafe {
            (
                NonNull::new_unchecked(t1),
                NonNull::new_unchecked(t2),
                NonNull::new_unchecked(t3),
                NonNull::new_unchecked(tablet_a),
                NonNull::new_unchecked(tablet_b),
            )
        };

        // Tracking the same tool twice is idempotent: same id, one table
        // row, one session listener — every tool-signal handler calls this
        // unconditionally, so a second announce must not double-link.
        // SAFETY: the session outlives the calls; every tool and tablet is
        // a live allocation outliving the session's use of it; no `&mut
        // Recorder` is live (the dispatcher holds null).
        let first = unsafe { track_tablet_tool(&session, t1_nn, tablet_a_nn) };
        let second = unsafe { track_tablet_tool(&session, t1_nn, tablet_a_nn) };
        assert_eq!(
            first, second,
            "re-tracking a tool must return its existing id"
        );
        assert_eq!(runtime.rt_debug_tablet_tool_count(), 1);
        assert_eq!(
            session.tablet_tools.borrow().len(),
            1,
            "re-tracking a tool must not link a second destroy listener"
        );

        // SAFETY: as above.
        unsafe {
            track_tablet_tool(&session, t2_nn, tablet_a_nn);
            track_tablet_tool(&session, t3_nn, tablet_b_nn);
        }
        assert_eq!(runtime.rt_debug_tablet_tool_count(), 3);
        assert_eq!(session.tablet_tools.borrow().len(), 3);

        // Tablet A dies: exactly what `on_input_destroy` runs for a dying
        // tablet device — forget every address it announced and drop each
        // tool's run-scoped destroy listener with it.
        for tool in runtime.take_tablet_tools_for_tablet(tablet_a_nn) {
            session
                .tablet_tools
                .borrow_mut()
                .remove(&(tool.as_ptr() as usize));
        }
        assert_eq!(
            runtime.rt_debug_tablet_tool_count(),
            1,
            "sweeping tablet A must evict exactly its two tools"
        );
        // SAFETY: every allocation is still live; addresses compared, never
        // dereferenced.
        unsafe {
            assert!(
                runtime.try_tablet_tool(t1).is_none(),
                "tablet A's first tool must miss after the sweep"
            );
            assert!(
                runtime.try_tablet_tool(t2).is_none(),
                "tablet A's second tool must miss after the sweep"
            );
            assert!(
                runtime.try_tablet_tool(t3).is_some(),
                "tablet B's tool must keep resolving after A's sweep"
            );
        }
        assert_eq!(
            session.tablet_tools.borrow().len(),
            1,
            "the sweep must drop exactly A's listeners"
        );

        // Tidy teardown: forget B's tool (and its listener) before freeing,
        // so no table names freed memory even for an instant.
        runtime.forget_tablet_tool(t3_nn);
        session.tablet_tools.borrow_mut().remove(&(t3 as usize));
        assert_eq!(runtime.rt_debug_tablet_tool_count(), 0);
        // SAFETY: every entry naming these allocations is gone; same
        // layouts as allocated.
        unsafe {
            dealloc(t1.cast(), Layout::new::<sys::wlr_tablet_tool>());
            dealloc(t2.cast(), Layout::new::<sys::wlr_tablet_tool>());
            dealloc(t3.cast(), Layout::new::<sys::wlr_tablet_tool>());
            dealloc(tablet_a.cast(), Layout::new::<sys::wlr_tablet>());
            dealloc(tablet_b.cast(), Layout::new::<sys::wlr_tablet>());
        }
    }

    /// A recorded pad resolves until its device forgets it, and a pad
    /// signal for an untracked pad announces nothing.
    #[test]
    fn tablet_pad_record_resolves_forget_misses_and_untracked_emit_is_silent() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let runtime = Runtime::new().expect("runtime");
        // A live recorder behind the session's dispatcher — the production
        // topology (`Backend::run` points the dispatcher at the handler
        // state) — so an emit that delivers is observed rather than
        // assumed. Sound: `recorder` outlives `session`, and no `&mut
        // Recorder` is live while either emit below runs, so the
        // dispatcher's deref aliases nothing.
        let mut recorder = Recorder::default();
        let mut session = test_session(&runtime, deliver_all::<Recorder>);
        session.dispatcher = Dispatcher::new(&mut recorder);

        // SAFETY: non-zero layout; null-checked below; scratch memory
        // whose address is only ever compared, never read or passed to
        // FFI — `record`/`try`/`forget` never dereference it.
        let pad = unsafe { alloc_zeroed(Layout::new::<sys::wlr_tablet_pad>()) }
            .cast::<sys::wlr_tablet_pad>();
        assert!(!pad.is_null(), "allocation failed");
        // SAFETY: non-null per the assert; no reference is ever formed.
        let pad_nn = unsafe { NonNull::new_unchecked(pad) };

        // Untracked: the pad signal must not announce an id that resolves
        // to nothing.
        emit_tablet_pad_event(&session, pad_nn);
        assert!(
            recorder.pads.is_empty(),
            "an untracked pad must emit nothing"
        );

        // Recorded without a v2 object (no manager and no seat exist here,
        // so none could be created — the honest `v2_created`): resolves,
        // and now the same signal announces exactly it.
        runtime.record_tablet_pad(pad_nn, false);
        assert_eq!(runtime.rt_debug_tablet_pad_count(), 1);
        // SAFETY: `pad` is live; compared, never dereferenced.
        let id = unsafe { runtime.try_tablet_pad(pad) }.expect("just recorded");
        emit_tablet_pad_event(&session, pad_nn);
        assert_eq!(
            recorder.pads,
            vec![id],
            "a tracked pad must announce exactly its id"
        );

        // Forgotten: misses again, and the signal goes silent with it.
        runtime.forget_tablet_pad(pad_nn);
        assert_eq!(runtime.rt_debug_tablet_pad_count(), 0);
        // SAFETY: as above.
        unsafe {
            assert!(
                runtime.try_tablet_pad(pad).is_none(),
                "a forgotten pad must miss"
            );
        }
        emit_tablet_pad_event(&session, pad_nn);
        assert_eq!(
            recorder.pads,
            vec![id],
            "a forgotten pad must emit nothing further"
        );

        // SAFETY: the only entry naming this allocation is gone; same
        // layout as allocated.
        unsafe { dealloc(pad.cast(), Layout::new::<sys::wlr_tablet_pad>()) };
    }

    /// The routing half of the feature: an `Event::PointerAxis` must reach
    /// `SeatHandler::pointer_axis`, with the milli-scaled integers the event
    /// carries (for `Eq`'s sake) converted back to the `f64`s the trait
    /// promises. Deliberately uses coordinates and a delta with a fractional
    /// part — an arm that forgot a `/ 1000.0` would still pass with whole
    /// numbers only if they were zero.
    #[test]
    fn a_pointer_axis_event_reaches_the_seat_handler_with_its_values_rescaled() {
        let runtime = Runtime::new().expect("runtime");
        let session = test_session(&runtime, deliver_all::<Recorder>);
        let mut state = Recorder::default();

        deliver_all(
            &session,
            &mut state,
            Event::PointerAxis {
                x_milli: 1234,
                y_milli: -56_780,
                axis: PointerAxis::Horizontal,
                delta_milli: -15_500,
                delta_discrete: -120,
                source: AxisSource::Finger,
                relative_direction: AxisRelativeDirection::Inverted,
                time_msec: 987_654,
            },
        );

        assert_eq!(
            state.seen,
            vec![(
                1.234,
                -56.78,
                PointerAxis::Horizontal,
                -15.5,
                -120,
                AxisSource::Finger,
                987_654
            )],
            "the handler must see the scroll exactly once, at the scene \
             coordinates and with the pixel delta the event encoded"
        );
    }
    /// The default is a no-op, not a panic or a swallow of the forward: a
    /// consumer that never mentions `pointer_axis` must still be deliverable
    /// to, which is what makes the method additive.
    #[test]
    fn a_handler_that_does_not_override_pointer_axis_still_takes_delivery() {
        struct Legacy;
        impl OutputHandler for Legacy {}
        impl crate::ToplevelHandler for Legacy {}
        impl crate::SeatHandler for Legacy {}
        impl crate::FdHandler for Legacy {}
        impl LoopHandler for Legacy {}

        let runtime = Runtime::new().expect("runtime");
        // The shared null-dispatcher helper, at the `Legacy` state type: the
        // defaults must still take delivery.
        let session = test_session(&runtime, deliver_all::<Legacy>);

        deliver_all(
            &session,
            &mut Legacy,
            Event::PointerAxis {
                x_milli: 0,
                y_milli: 0,
                axis: PointerAxis::Vertical,
                delta_milli: 15_000,
                delta_discrete: 120,
                source: AxisSource::Wheel,
                relative_direction: AxisRelativeDirection::Identical,
                time_msec: 1,
            },
        );
    }
}

#[cfg(test)]
mod pointer_protocol_delivery_tests {
    use super::*;

    /// Records what the four pointer-protocol hooks were called with. Every
    /// other handler method is defaulted, so the empty impls below are the
    /// whole `Handlers` bound `deliver_all` needs.
    #[derive(Default)]
    struct Recorder {
        relative: Vec<(f64, f64, u32)>,
        constraints: Vec<ConstraintId>,
        began: Vec<GestureId>,
        ended: Vec<GestureId>,
    }

    impl OutputHandler for Recorder {}
    impl crate::ToplevelHandler for Recorder {}
    impl crate::FdHandler for Recorder {}
    impl LoopHandler for Recorder {}

    impl crate::SeatHandler for Recorder {
        fn relative_motion(&mut self, dx: f64, dy: f64, time_msec: u32) {
            self.relative.push((dx, dy, time_msec));
        }

        fn pointer_constraint_committed(&mut self, id: ConstraintId) {
            self.constraints.push(id);
        }

        fn gesture_began(&mut self, id: GestureId) {
            self.began.push(id);
        }

        fn gesture_ended(&mut self, id: GestureId) {
            self.ended.push(id);
        }
    }

    #[test]
    fn relative_motion_survives_the_queue_with_milli_precision() {
        let runtime = Runtime::new().expect("runtime");
        let session = test_session(&runtime, deliver_all::<Recorder>);
        let mut state = Recorder::default();

        deliver_all(
            &session,
            &mut state,
            Event::RelativeMotion {
                dx_milli: 1_500,
                dy_milli: -2_500,
                time_msec: 7,
            },
        );

        assert_eq!(
            state.relative,
            vec![(1.5, -2.5, 7)],
            "the handler must see the raw deltas exactly once, converted back from milli"
        );
    }

    #[test]
    fn constraint_and_gesture_events_route_their_ids() {
        let runtime = Runtime::new().expect("runtime");
        let session = test_session(&runtime, deliver_all::<Recorder>);
        let mut state = Recorder::default();

        let constraint = ConstraintId::dangling_nth_for_test(1);
        let gesture = GestureId::dangling_nth_for_test(2);
        deliver_all(
            &session,
            &mut state,
            Event::PointerConstraintCommitted(constraint),
        );
        deliver_all(&session, &mut state, Event::GestureBegan(gesture));
        deliver_all(&session, &mut state, Event::GestureEnded(gesture));

        assert_eq!(state.constraints, vec![constraint]);
        assert_eq!(state.began, vec![gesture]);
        assert_eq!(state.ended, vec![gesture]);
    }

    /// The defaults are no-ops, not panics: a consumer that never mentions
    /// the pointer-protocol hooks must still be deliverable to, which is
    /// what makes each method additive.
    #[test]
    fn a_handler_that_overrides_nothing_still_takes_delivery() {
        struct Legacy;
        impl OutputHandler for Legacy {}
        impl crate::ToplevelHandler for Legacy {}
        impl crate::SeatHandler for Legacy {}
        impl crate::FdHandler for Legacy {}
        impl LoopHandler for Legacy {}

        let runtime = Runtime::new().expect("runtime");
        // The shared null-dispatcher helper, at the `Legacy` state type: the
        // defaults must still take delivery.
        let session = test_session(&runtime, deliver_all::<Legacy>);

        deliver_all(
            &session,
            &mut Legacy,
            Event::RelativeMotion {
                dx_milli: 0,
                dy_milli: 0,
                time_msec: 1,
            },
        );
        deliver_all(
            &session,
            &mut Legacy,
            Event::PointerConstraintCommitted(ConstraintId::dangling_nth_for_test(1)),
        );
        deliver_all(
            &session,
            &mut Legacy,
            Event::GestureBegan(GestureId::dangling_nth_for_test(2)),
        );
        deliver_all(
            &session,
            &mut Legacy,
            Event::GestureEnded(GestureId::dangling_nth_for_test(2)),
        );
    }

    /// Building a frame against a seatless runtime, and sending through it,
    /// does not fault: the token methods resolve the seat per send and no-op
    /// on a miss. Named for what it proves — every send here returns `()`,
    /// so there is no delivery oracle to assert on; `seat()` being `None` is
    /// the only observable, asserted before the sends.
    #[test]
    fn seatless_frame_construction_does_not_panic() {
        let runtime = Runtime::new().expect("runtime");
        assert!(
            runtime.seat_ptr().is_none(),
            "no seat was ever created on this runtime"
        );
        let frame = PointerFrame::of(&runtime);
        assert!(frame.seat().is_none());
        frame.send_motion(1, 2.0, 3.0);
        frame.send_button(
            1,
            0x110,
            sys::wl_pointer_button_state::WL_POINTER_BUTTON_STATE_PRESSED,
        );
        frame.clear_focus();
        frame.finish();
    }

    /// With no gestures manager (and no seat), there is no forwarding
    /// session: every caller no-ops while the handler events still fire.
    #[test]
    fn gesture_phase_misses_without_manager_or_seat() {
        let runtime = Runtime::new().expect("runtime");
        assert!(GesturePhase::of(&runtime).is_none());
    }
}

#[cfg(test)]
mod touch_switch_delivery_tests {
    use super::*;

    /// Records what the four touch/switch hooks were called with. Every
    /// other handler method is defaulted, so the empty impls below are the
    /// whole `Handlers` bound `deliver_all` needs.
    #[derive(Default)]
    struct Recorder {
        downs: Vec<TouchId>,
        ups: Vec<TouchId>,
        cancelled: u32,
        toggles: Vec<(SwitchId, bool)>,
    }

    impl OutputHandler for Recorder {}
    impl crate::ToplevelHandler for Recorder {}
    impl crate::FdHandler for Recorder {}
    impl LoopHandler for Recorder {}

    impl crate::SeatHandler for Recorder {
        fn touch_down(&mut self, id: TouchId) {
            self.downs.push(id);
        }

        fn touch_up(&mut self, id: TouchId) {
            self.ups.push(id);
        }

        fn touch_cancelled(&mut self) {
            self.cancelled += 1;
        }

        fn switch_toggled(&mut self, id: SwitchId, on: bool) {
            self.toggles.push((id, on));
        }
    }

    #[test]
    fn touch_and_switch_events_route_their_payloads() {
        let runtime = Runtime::new().expect("runtime");
        let session = test_session(&runtime, deliver_all::<Recorder>);
        let mut state = Recorder::default();

        let down = TouchId::dangling_nth_for_test(1);
        let up = TouchId::dangling_nth_for_test(2);
        let switch = SwitchId::dangling_nth_for_test(3);
        deliver_all(&session, &mut state, Event::TouchDown(down));
        deliver_all(&session, &mut state, Event::TouchUp(up));
        deliver_all(&session, &mut state, Event::TouchCancelled);
        deliver_all(&session, &mut state, Event::SwitchToggled(switch, true));
        deliver_all(&session, &mut state, Event::SwitchToggled(switch, false));

        assert_eq!(state.downs, vec![down]);
        assert_eq!(state.ups, vec![up]);
        assert_eq!(state.cancelled, 1);
        assert_eq!(state.toggles, vec![(switch, true), (switch, false)]);
    }

    /// The defaults are no-ops, not panics: a consumer that never mentions
    /// the touch/switch hooks must still be deliverable to, which is what
    /// makes each method additive.
    #[test]
    fn a_handler_that_overrides_nothing_still_takes_delivery() {
        struct Legacy;
        impl OutputHandler for Legacy {}
        impl crate::ToplevelHandler for Legacy {}
        impl crate::SeatHandler for Legacy {}
        impl crate::FdHandler for Legacy {}
        impl LoopHandler for Legacy {}

        let runtime = Runtime::new().expect("runtime");
        // The shared null-dispatcher helper, at the `Legacy` state type: the
        // defaults must still take delivery.
        let session = test_session(&runtime, deliver_all::<Legacy>);

        deliver_all(
            &session,
            &mut Legacy,
            Event::TouchDown(TouchId::dangling_nth_for_test(1)),
        );
        deliver_all(
            &session,
            &mut Legacy,
            Event::TouchUp(TouchId::dangling_nth_for_test(1)),
        );
        deliver_all(&session, &mut Legacy, Event::TouchCancelled);
        deliver_all(
            &session,
            &mut Legacy,
            Event::SwitchToggled(SwitchId::dangling_nth_for_test(2), true),
        );
    }

    /// A frame with no seat sends nothing and closes nothing: the token
    /// methods resolve the seat per send and no-op on a miss, so building a
    /// frame against a seatless runtime must not fault. The down/up serials
    /// read `0` for the same reason `EnteredTextInput::finish` hands back
    /// `CommitSerial(0)` when stale: nothing went out, so there is no
    /// serial for it.
    #[test]
    fn a_seatless_touch_frame_is_a_quiet_no_op() {
        let runtime = Runtime::new().expect("runtime");
        assert!(
            runtime.seat_ptr().is_none(),
            "no seat was ever created on this runtime"
        );
        let frame = TouchFrame::of(&runtime);
        // SAFETY: null is the documented miss case for a live-or-null
        // surface contract — and the seat is gone, so the surface is never
        // even reached.
        assert_eq!(
            unsafe { frame.send_down(std::ptr::null_mut(), 1, 7, 2.0, 3.0) },
            0
        );
        frame.send_motion(1, 7, 2.0, 3.0);
        assert_eq!(frame.send_up(1, 7), 0);
        assert_eq!(
            frame.send_cancel(7),
            CancelOutcome::NoSeat,
            "no seat, so no cancel notify could have been emitted"
        );
        TouchFrame::of(&runtime).send_frame();
    }
}
