//! wlr-layer-shell-unstable-v1: panels, launchers, wallpapers and other
//! surfaces anchored to an output's edges rather than positioned by the
//! compositor's own window management, added to this crate in 0.20.11.
//!
//! # The timing hazard: confirmed, and it is a hard abort
//!
//! xdg-decoration's `set_decoration_mode` (see `decoration.rs`'s own doc)
//! stages its answer instead of sending it immediately because
//! `wlr_xdg_surface_schedule_configure` asserts `surface->initialized`, and
//! that flag only flips true during the toplevel's first commit — so a
//! preference the client stated before ever committing (the ordinary case)
//! cannot be answered synchronously. `wlr_layer_surface_v1` carries the
//! identically-named fields `initialized`/`initial_commit`, and the
//! identical hazard is confirmed here too, from the shipped binary rather
//! than from source:
//!
//! `wlr_layer_surface_v1_configure` contains `assert(surface->initialized);`
//! at `types/wlr_layer_shell_v1.c:318` — confirmed by disassembling
//! `libwlroots-0.20.so` (the distribution ships wlroots **without**
//! `NDEBUG`, so the `__assert_fail` call and its four string arguments —
//! `"surface->initialized"`, `"types/wlr_layer_shell_v1.c"`, line `318`,
//! `"wlr_layer_surface_v1_configure"` — are present in the release binary)
//! and cross-checked against `offsetof(struct wlr_layer_surface_v1,
//! initialized)` computed from the installed 0.20 header, which matches the
//! offset the assert reads. **Calling `wlr_layer_surface_v1_configure`
//! before this surface's first commit aborts the whole compositor
//! process** — identical severity to the xdg-decoration hazard this
//! module's staged-answer shape is modeled on.
//!
//! It is load-bearing a second way, also confirmed from the binary:
//! `layer_surface_reset`, invoked from `layer_surface_role_commit` on the
//! surface's *unmap* commit, resets `initialized` back to `false` (proved by
//! the `assert(!surface->initialized)` immediately after the reset call in
//! the same disassembly). So a layer surface re-enters the uninitialized
//! state after **every** unmap, not only before its first ever commit, and
//! [`crate::Runtime::configure_layer_surface`] called from
//! [`crate::ToplevelHandler::layer_surface_unmapped`] — or from any point
//! after an unmap and before the surface's next commit — would abort
//! exactly the same way without this staging. The implementation already
//! handles this correctly, because it stages on wlroots' own `initialized`
//! flag rather than on any state of its own, and that flag mirrors both
//! windows (pre-first-commit and post-unmap) identically. **This is not
//! incidental and the staging must never be simplified away to an
//! unconditional immediate send** — that would reintroduce a
//! compositor-killing abort on two different, both entirely legal, client
//! orderings.
//!
//! [`crate::Runtime::configure_layer_surface`] applies the identical
//! staged-answer shape [`crate::decoration::DecorationEntry`] uses for
//! `set_decoration_mode`: a call that lands before the surface is initialized
//! records the size instead of sending it, and `backend.rs`'s
//! `on_layer_surface_commit` flushes it — for real, now that `initialized` is
//! true — the moment this surface's own initial commit is processed. See that
//! function's own doc for why a flush cannot double-send even when a handler
//! also answers from inside the commit callback itself.
//!
//! Unlike `DecorationEntry`, there is no `answered`/latching mechanism here:
//! xdg-decoration needs one because *two* independent sites
//! (`on_surface_commit`'s "the client never asked" path and
//! `on_new_toplevel_decoration`'s late-creation path) can each try to supply
//! a synthetic default and must not double-answer a request the other, or the
//! handler itself, already settled. A layer surface's configure has exactly
//! one origin — whatever [`crate::Runtime::configure_layer_surface`] itself
//! records — so there is nothing else that could race it, and reusing a
//! `Cell<Option<(u32, u32)>>` as its own "is anything outstanding" flag is
//! sufficient.
//!
//! # Answering `new_layer_surface` is mandatory
//!
//! Unlike xdg-shell, nothing in this crate's dispatch layer sends a
//! fallback configure for a layer surface. `on_surface_commit` unconditionally
//! schedules one for a toplevel that never got an answer; no equivalent
//! exists here, because there is no universally sane default size to invent
//! for a surface that asked for `0x0`. A [`crate::ToplevelHandler`] that
//! ignores [`crate::ToplevelHandler::new_layer_surface`] (and every
//! subsequent [`crate::ToplevelHandler::layer_surface_commit`]) therefore
//! leaves that client's layer surface **permanently unmapped** — it is
//! waiting for a configure that will never come. Call
//! [`crate::Runtime::configure_layer_surface`] from at least one of those two
//! handler methods for every layer surface this crate hands you, or that
//! client hangs forever.
//!
//! # `pending` vs `current`, and when each accessor reads which
//!
//! Every accessor on [`LayerSurface`] except
//! [`keyboard_interactive`](LayerSurface::keyboard_interactive) reads
//! `pending`, deliberately — see [`LayerSurface::layer`]'s own doc for why
//! that is right at `new_layer_surface`, before any commit exists.
//! `pending` and `current` agree whenever
//! [`crate::ToplevelHandler::layer_surface_commit`] is delivered
//! synchronously with the commit that produced it, which is the ordinary
//! case. They can disagree, narrowly, under deferred event delivery: if a
//! handler queues delivery rather than running it inline (see
//! `dispatch.rs`), further client requests may land in `pending` before the
//! queued handler call actually runs, so a `pending`-reading accessor can
//! report state the client has not committed yet by the time the handler
//! sees it. Worth knowing since these are frozen accessor semantics, even
//! though no handler in this crate's own examples triggers it.
//! [`keyboard_interactive`](LayerSurface::keyboard_interactive) reads
//! `current` instead, and has its own timing caveat — see its doc.

use std::marker::PhantomData;
use std::ptr::NonNull;

use crate::id::find_id;
use crate::requests::{self, Client, Request, Resource};
use crate::{OutputId, sys};

/// Identifies a layer surface for as long as the consumer chooses to
/// remember it.
///
/// Storable, comparable and hashable — unlike a handle, which cannot escape
/// the handler it was passed to. Ids are never reused within a process; see
/// [`crate::ToplevelId`], whose own doc this mirrors, for the full argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayerSurfaceId(pub(crate) u64);

impl LayerSurfaceId {
    /// An id no live layer surface can have, for testing the "unknown id"
    /// path.
    ///
    /// Public because "every by-id operation reports a miss rather than
    /// dereferencing" is a promise to consumers, and a promise nobody can
    /// write a test for is not one. Not for production code — an id from a
    /// real layer surface is the one [`LayerSurface::id`] returns, and it
    /// stops resolving once the [`Backend::run_all`](crate::Backend::run_all)
    /// call that announced it has returned, at which point it behaves
    /// exactly like this one.
    ///
    /// That every by-id operation misses on this value is part of the frozen
    /// contract, not an implementation accident: ids come from a process-wide
    /// counter that starts at 1, only ever increments, and never reuses a
    /// value, so `u64::MAX` cannot be handed to a real layer surface.
    pub fn dangling_for_test() -> LayerSurfaceId {
        LayerSurfaceId(u64::MAX)
    }
}

/// Which of wlr-layer-shell's four stacking bands a surface belongs to,
/// lowest to highest: `Background`, `Bottom`, `Top`, `Overlay`.
///
/// # The banded-tree scene design
///
/// This crate's scene graph gives each of the four layers its own scene
/// sub-tree, plus a fifth for ordinary toplevels, as direct children of the
/// scene root, created once in this fixed bottom-to-top order at
/// [`crate::Runtime::init_graphics`] time:
/// `Background` < `Bottom` < *toplevels* < `Top` < `Overlay`. See
/// `runtime.rs`'s `Graphics::background_band` for the mechanism (why
/// creating them in this order at start-of-day fixes their relative
/// stacking order permanently, using `wlr_scene_tree_create`'s own
/// append-at-the-end behavior).
///
/// A layer surface's scene node is created directly inside its own band
/// (`backend.rs`'s `on_new_layer_surface`), and reparented into a different
/// band (`wlr_scene_node_reparent`) whenever a later commit reports a
/// different `Layer` than the one it was placed under — a client is free to
/// send `set_layer` after mapping, and this crate follows that change
/// automatically rather than leaving the surface stacked where it started.
/// Every toplevel lives inside the toplevel band instead of directly under
/// the scene root; [`crate::Runtime::raise_toplevel`] now only reorders a
/// toplevel among *other toplevels*, which is correct because the bands
/// make the cross-band ordering structural rather than something any raise
/// call needs to maintain — see that method's own doc for the detail.
///
/// This is the design 0.20.11 ships with. It replaces a two-band
/// approximation that existed only on unpublished, pre-freeze commits of
/// this crate (collapsing all four layers into "below toplevels" / "above
/// toplevels" by raising or lowering once at creation) — never released,
/// caught before publish. That approximation broke the instant a second
/// toplevel was created after a `Top` panel: new toplevels appended above
/// every existing sibling, including that panel, and
/// [`crate::Runtime::raise_toplevel`] raised a toplevel above every sibling
/// too, `Top`/`Overlay` layer surfaces included — exactly the
/// panel-above-windows case a real compositor needs, which is why it never
/// shipped. The banded-tree design has no such failure mode: a `Top`/`Overlay`
/// layer surface's node can never become a
/// descendant of the toplevel band, and a toplevel's node can never become
/// a descendant of `Top`/`Overlay`, regardless of creation order, raise
/// calls, or how many toplevels or layer surfaces come and go afterward.
///
/// **There is no `raise_layer_surface` method, and none is needed.** Band
/// ordering is structural: a `Top`-band layer surface's node is always
/// above every toplevel-band and `Background`/`Bottom`-band node, in every
/// scene traversal, with no raise call required to establish or maintain
/// that. A `raise_layer_surface` would only ever have something to do
/// *within* a band (ordering two `Top` surfaces relative to each other),
/// which this crate does not need for its current consumer and does not
/// expose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Layer {
    /// Below everything, typically a wallpaper.
    Background,
    /// Above `Background`, below ordinary toplevels — docks, status bars
    /// that want to sit under a maximized window.
    Bottom,
    /// Above ordinary toplevels — panels, launchers.
    Top,
    /// Above everything, including `Top` — on-screen keyboards, lock
    /// screens, notifications.
    Overlay,
}

impl Layer {
    /// Decode `zwlr_layer_shell_v1_layer`'s wire values (0–3, background to
    /// overlay), verified against the generated bindings rather than assumed.
    ///
    /// Any value outside `0..=3` maps to [`Layer::Overlay`] rather than
    /// panicking: a future protocol extension widening the enum is not this
    /// crate's concern to reject, and "unknown stacks highest" is the safer
    /// default of the two directions — a misclassified surface obscured by
    /// everything else is merely wrong, one placed on top of everything else
    /// by mistake is at least *visible*, and a compositor is better placed to
    /// notice and fix a surface it can see than to hunt for one it cannot.
    pub(crate) fn from_raw(v: u32) -> Layer {
        match v {
            0 => Layer::Background,
            1 => Layer::Bottom,
            2 => Layer::Top,
            _ => Layer::Overlay,
        }
    }
}

/// A layer surface's margins (`zwlr_layer_surface_v1.set_margin`): the
/// distance, in surface-local pixels, to keep from each anchored edge of the
/// output (or of the area left by other surfaces' exclusive zones). A margin
/// on an edge the surface is not anchored to has no effect, per the
/// protocol; this reports all four as sent.
///
/// Values are the client's own, unvalidated: wlr-layer-shell bounds them by
/// nothing but `i32`, and they may be negative. Clamp before feeding them
/// into placement arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LayerMargin {
    /// Distance from the top edge.
    pub top: i32,
    /// Distance from the right edge.
    pub right: i32,
    /// Distance from the bottom edge.
    pub bottom: i32,
    /// Distance from the left edge.
    pub left: i32,
}

/// Which edge(s) of the output a layer surface is anchored to.
///
/// Same shape as [`crate::Edges`], and for the same reason: wlr-layer-shell's
/// `anchor` is a small, closed, protocol-frozen bitmask, and four named
/// fields make a check at the call site (`anchor.top`) read straight through
/// with no bit constant to look up. Unlike `Edges`, more than two bits may be
/// set at once for a perfectly ordinary reason — a surface anchored to all
/// four edges is stretched to fill the output, which is exactly how a
/// wallpaper or a full-width bar anchors itself — so no "at most one axis"
/// invariant is implied or checked here.
///
/// `Default` is every field `false` — anchored to no edge, which
/// wlr-layer-shell treats as "centered, sized to the surface's own desired
/// size" — matching [`Edges`](crate::Edges)' own `Default`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Anchor {
    /// Anchored to the output's top edge.
    pub top: bool,
    /// Anchored to the output's bottom edge.
    pub bottom: bool,
    /// Anchored to the output's left edge.
    pub left: bool,
    /// Anchored to the output's right edge.
    pub right: bool,
}

impl Anchor {
    /// Decode `zwlr_layer_surface_v1_anchor`'s bitmask: `top` = 1, `bottom` =
    /// 2, `left` = 4, `right` = 8, verified against the generated protocol
    /// header (`wlr_layer_surface_v1_state::anchor` itself is a plain `u32`
    /// in the bindings — wlroots declares the field as `uint32_t`, not the
    /// enum type, so there is no `sys::` symbol to check this module's own
    /// tests against; see this module's tests for the fuller note). Unknown
    /// bits are ignored, the same "not this crate's concern to reject"
    /// reasoning [`Edges::from_xdg`](crate::Edges::from_xdg) documents for
    /// its own bitmask.
    pub(crate) fn from_bits(bits: u32) -> Anchor {
        let (top, bottom, left, right) = crate::toplevel::decode_edge_bits(bits);
        Anchor {
            top,
            bottom,
            left,
            right,
        }
    }
}

/// A wlr-layer-shell surface, borrowed for the duration of a handler call.
///
/// Same shape as [`crate::Toplevel`], for the same reason: a
/// `wlr_layer_surface_v1` is freed whenever its client says so, so a handle
/// that escapes the handler it was passed to is a use-after-free. The
/// lifetime and the private constructor make that a compile error. The id is
/// attached with `wlr_addon` to the layer surface's **surface**, mirroring
/// [`crate::ToplevelId`]'s own placement and for the identical reason: the
/// role object has no addon set of its own, `wlr_surface` does, and the two
/// die together.
pub struct LayerSurface<'h> {
    raw: NonNull<sys::wlr_layer_surface_v1>,
    id: LayerSurfaceId,
    _scope: PhantomData<&'h ()>,
}

/// Hand-written rather than derived, for the same reason
/// [`Toplevel`](crate::Toplevel)'s is: the `PhantomData` scope marker has no
/// value to print, and a raw pointer printed by a derive is neither useful
/// nor stable across runs.
impl std::fmt::Debug for LayerSurface<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayerSurface")
            .field("id", &self.id)
            .field("layer", &self.layer())
            .field("anchor", &self.anchor())
            .field("output_id", &self.output_id())
            .finish()
    }
}

impl<'h> LayerSurface<'h> {
    /// # Safety
    ///
    /// `raw` must be a live `wlr_layer_surface_v1` whose surface carries the
    /// id addon that produced `id`, and the returned handle must not outlive
    /// the callback it was created for.
    pub(crate) unsafe fn from_raw_with_id(
        raw: *mut sys::wlr_layer_surface_v1,
        id: LayerSurfaceId,
    ) -> LayerSurface<'h> {
        LayerSurface {
            raw: NonNull::new(raw).expect("wlroots handed us a null layer surface"),
            id,
            _scope: PhantomData,
        }
    }

    /// This layer surface's stable identity, safe to store beyond the
    /// handler.
    pub fn id(&self) -> LayerSurfaceId {
        self.id
    }

    /// What the client says that this surface is for: a panel, a launcher, a
    /// wallpaper. Copied out, and with a replacement character for what is not
    /// UTF-8.
    ///
    /// Any client may say anything here, so this alone does not tell whose
    /// surface it is. For that, see [`pid`](Self::pid) and
    /// [`security_context`](Self::security_context).
    ///
    /// Added in 0.20.43.
    #[must_use]
    pub fn namespace(&self) -> String {
        // SAFETY: the handle's lifetime guarantees the layer surface is live,
        // and wlroots gives each one a copy of the string that it keeps for as
        // long.
        unsafe { crate::runtime::copy_nullable_string((*self.raw.as_ptr()).namespace) }
            .unwrap_or_default()
    }

    /// The process that made the client's socket, unless it has no number in the
    /// compositor's pid namespace.
    ///
    /// That need not be the one that uses the connection now. A process can
    /// connect, leave the connection to a child, and then run a program that you
    /// trust in its own place. Of a socket pair (`WAYLAND_SOCKET`) it is whoever
    /// made the pair, which may be the compositor. And once the process has
    /// ended, another one can get its number.
    ///
    /// So to look up which program the process runs proves nothing. What you can
    /// rely on is that it is a child that you started yourself, have not reaped
    /// yet, and that connects by itself. For one in a sandbox see
    /// [`security_context`](Self::security_context).
    ///
    /// Added in 0.20.43.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        // SAFETY: the handle's lifetime guarantees the layer surface is live, so
        // its `resource` is null or a live `wl_resource`.
        unsafe {
            let client = crate::security_context::client_of((*self.raw.as_ptr()).resource)?;
            crate::security_context::credentials(client).0
        }
        .filter(|pid| *pid != 0)
    }

    /// The security context that a sandbox attached to the connection of this
    /// surface's client. `runtime` is the one that runs.
    ///
    /// Never one without
    /// [`create_security_context_manager`](crate::Runtime::create_security_context_manager),
    /// so `None` does not show that the client is outside of any sandbox. It is
    /// `None` as well while the client disconnects. So ask in
    /// [`new_layer_surface`](crate::ToplevelHandler::new_layer_surface), and
    /// remember the answer.
    ///
    /// Added in 0.20.43.
    #[must_use]
    pub fn security_context(&self, runtime: &crate::Runtime) -> Option<crate::SecurityContext> {
        // SAFETY: as `pid`, and a client that has a live resource is live.
        unsafe {
            let client = crate::security_context::client_of((*self.raw.as_ptr()).resource)?;
            runtime.lookup_security_context(client.as_ptr())
        }
    }

    /// The output the client asked to be placed on, if it named one.
    ///
    /// `None` when the client left `output` unset in its
    /// `get_layer_surface` request — wlr-layer-shell's own doc for
    /// `wlr_layer_shell_v1::events::new_surface` puts it plainly: "the
    /// output may be NULL. In this case, it is your responsibility to assign
    /// an output before returning" — so `None` here is the ordinary case a
    /// compositor is expected to handle, not an edge case.
    ///
    /// Also `None`, defensively, if `output` is non-null but this crate
    /// cannot find an id for it — which should not happen (every output this
    /// crate has announced already carries one; see `backend.rs`'s
    /// `on_new_output`) but is not treated as a panic-worthy invariant
    /// violation in a method with no way to report one.
    ///
    /// wlr-layer-shell's own doc names the compositor's responsibility
    /// plainly — "it is your responsibility to assign an output before
    /// returning" — and [`crate::Runtime::set_layer_surface_output`]
    /// (0.20.12) is how a consumer discharges it: call it from
    /// [`crate::ToplevelHandler::new_layer_surface`] whenever this method
    /// reports `None` for a surface that just arrived. Nothing in this
    /// crate dereferences `(*ls).output` itself before that — `output_id`
    /// only reads and null-checks it — so a layer surface a consumer
    /// leaves without one simply reports `None` forever rather than
    /// crashing anything; assigning one is a real compositor responsibility
    /// this crate cannot discharge on a consumer's behalf (it does not know
    /// which output a given surface belongs on), not a defect.
    pub fn output_id(&self) -> Option<OutputId> {
        // SAFETY: the handle's lifetime guarantees the layer surface is
        // live; `output` is read and null-checked before use, so a null
        // `output` returns `None` without any dereference. A *non-null*
        // `output` is guaranteed to name a live output: the only writer is
        // `Runtime::set_layer_surface_output`, and `Runtime::forget_output`
        // nulls this field on every output destroy before wlroots frees the
        // output (it is the single choke point on the destroy path — see its
        // own doc), so a stale pointer to a freed output is never left here to
        // dereference. When non-null this crate's own `on_new_output`
        // guarantees the named output's addon set is initialised.
        unsafe {
            let output = (*self.raw.as_ptr()).output;
            if output.is_null() {
                return None;
            }
            find_id(&raw const (*output).addons).map(OutputId)
        }
    }

    /// Which stacking band the client asked for.
    ///
    /// Read from `pending` rather than `current`: wlr-layer-shell's own doc
    /// says the client has already stated its anchors, layer and margins by
    /// the time `new_surface` fires, and that is before any commit has
    /// landed — so `current`, which only reflects what has actually been
    /// committed, would read the layer's zero value (`Background`) for every
    /// surface until its first commit, rather than what the client actually
    /// requested.
    pub fn layer(&self) -> Layer {
        // SAFETY: as `output_id`.
        unsafe { Layer::from_raw((*self.raw.as_ptr()).pending.layer.0) }
    }

    /// Which edge(s) of the output the client asked to anchor to. Read from
    /// `pending`, for the same reason [`layer`](LayerSurface::layer) is.
    pub fn anchor(&self) -> Anchor {
        // SAFETY: as `output_id`.
        unsafe { Anchor::from_bits((*self.raw.as_ptr()).pending.anchor) }
    }

    /// The space, in surface-local pixels, the client asked the compositor to
    /// reserve for this surface along its anchored edge. wlr-layer-shell
    /// defines `0` as "reserve nothing" and *any negative value* as "the
    /// client would not like to be moved to avoid occluding surfaces with a
    /// positive exclusive zone" — `-1` is the conventional negative value to
    /// send, but it is not privileged by the protocol over `-2` or any other
    /// negative number; a positive value is the ordinary "reserve this many
    /// pixels" case, a bar's height, say. This crate passes the raw value
    /// through rather than collapsing every negative value into one, since a
    /// caller that cares about the exact number a client sent needs it
    /// intact. A positive value only has a defined edge to apply
    /// to for certain anchor configurations — wlroots'
    /// `wlr_layer_surface_v1_get_exclusive_edge` reports `WLR_EDGE_NONE` for
    /// a nonpositive zone regardless of anchor. Read from `pending`, for the
    /// same reason [`layer`](LayerSurface::layer) is.
    pub fn exclusive_zone(&self) -> i32 {
        // SAFETY: as `output_id`.
        unsafe { (*self.raw.as_ptr()).pending.exclusive_zone }
    }

    /// The client's margins, [`LayerMargin`]. Read from `pending`, for the
    /// same reason [`layer`](LayerSurface::layer) is.
    pub fn margin(&self) -> LayerMargin {
        // SAFETY: as `output_id`.
        unsafe {
            let m = &(*self.raw.as_ptr()).pending.margin;
            LayerMargin {
                top: m.top,
                right: m.right,
                bottom: m.bottom,
                left: m.left,
            }
        }
    }

    /// The client's requested size, in surface-local pixels. Either
    /// component may be `0`, which wlr-layer-shell defines as "let the
    /// compositor decide" for that axis. Read from `pending`, for the same
    /// reason [`layer`](LayerSurface::layer) is.
    ///
    /// **Neither component is bounded above.** This is the client's raw,
    /// unvalidated `desired_width`/`desired_height`, and wlr-layer-shell puts
    /// no ceiling on either — a client can send anything up to `u32::MAX`.
    /// Combined with the `0`-means-"decide" case, that means a caller must
    /// treat this as an unclamped range on *both* ends before feeding it into
    /// signed arithmetic: casting an unbounded `u32` to `i32` (or subtracting
    /// it from one) can go negative or overflow once the value nears 2^31,
    /// which — if that happens inside a wlroots callback — aborts the whole
    /// compositor process rather than merely erroring. Clamp to a sane
    /// maximum (the output's own dimension, or a fixed cap well under
    /// `i32::MAX`) before use; see `examples/layers.rs`'s
    /// `new_layer_surface` for the pattern.
    pub fn desired_size(&self) -> (u32, u32) {
        // SAFETY: as `output_id`.
        unsafe {
            let pending = &(*self.raw.as_ptr()).pending;
            (pending.desired_width, pending.desired_height)
        }
    }

    /// Whether this surface currently wants keyboard focus at all —
    /// `exclusive` or `on_demand`, either of which the client can be given;
    /// `false` only for `none`, wlr-layer-shell's default.
    ///
    /// Read from `current.keyboard_interactive`, which the protocol defines
    /// as an enum with three values rather than a bool
    /// (`none` = 0, `exclusive` = 1, `on_demand` = 2), so this is `!= 0`
    /// rather than a single equality check — collapsing the two "wants
    /// focus" values into one `bool` here, since neither this crate nor
    /// [`crate::Runtime::focus_layer_keyboard`] treats an `on_demand`
    /// request any differently from an `exclusive` one; a compositor that
    /// needs to tell them apart reaches into the distinction itself rather
    /// than through this accessor.
    ///
    /// `current`, not `pending`, unlike every other accessor on this type:
    /// this is what the brief for this method names explicitly, and unlike
    /// layer/anchor/exclusive-zone/size — which a compositor needs at
    /// `new_surface`, before any commit exists — keyboard interactivity only
    /// matters once a surface is actually being considered for focus, which
    /// cannot happen before it is mapped, which cannot happen before at
    /// least one commit.
    ///
    /// **Reads as `false` for every surface when called from
    /// [`crate::ToplevelHandler::new_layer_surface`].** `current` is
    /// entirely zeroed until the surface's first commit —
    /// `zwlr_layer_shell_v1.get_layer_surface` only ever writes
    /// `pending.layer` at creation, confirmed by disassembling
    /// `libwlroots-0.20.so` — so this always reports `false` there
    /// regardless of what the client asked for. Call this from
    /// [`crate::ToplevelHandler::layer_surface_commit`] instead, where
    /// `current` has just been populated by the commit that triggered the
    /// call; this crate's own `examples/layers.rs` originally called it from
    /// `new_layer_surface` and its keyboard-focus path was consequently dead
    /// code until that was fixed.
    pub fn keyboard_interactive(&self) -> bool {
        // SAFETY: as `output_id`.
        unsafe { (*self.raw.as_ptr()).current.keyboard_interactive.0 != 0 }
    }

    /// Call `f` for every surface in this layer surface's tree — its own
    /// surface, its sub-surfaces and any popups — root first.
    ///
    /// The layer-shell sibling of
    /// [`Surface::for_each_surface`](crate::Surface::for_each_surface),
    /// wrapping `wlr_layer_surface_v1_for_each_surface`; see that method for
    /// the closure/handle rules, which apply verbatim (the handle is built
    /// without a tearing manager).
    pub fn for_each_surface(&self, mut f: impl FnMut(&crate::Surface<'_>, i32, i32)) {
        // SAFETY: the handle's lifetime guarantees the layer surface is live;
        // the helper runs the walk synchronously and `f` does not outlive it.
        unsafe {
            crate::surface::for_each_surface_with(&mut f, |iterate, data| {
                sys::wlr_layer_surface_v1_for_each_surface(self.raw.as_ptr(), iterate, data);
            });
        }
    }

    /// Call `f` for every surface in this layer surface's **popup** tree only,
    /// root first.
    ///
    /// The `wlr_layer_surface_v1_for_each_popup_surface` sibling of
    /// [`for_each_surface`](Self::for_each_surface), for a compositor that wants
    /// to place or render only a panel's menus. Same closure/handle rules.
    pub fn for_each_popup_surface(&self, mut f: impl FnMut(&crate::Surface<'_>, i32, i32)) {
        // SAFETY: as for `for_each_surface`.
        unsafe {
            crate::surface::for_each_surface_with(&mut f, |iterate, data| {
                sys::wlr_layer_surface_v1_for_each_popup_surface(self.raw.as_ptr(), iterate, data);
            });
        }
    }

    /// Hit-test this layer surface's tree at a point in its own surface-local
    /// coordinates.
    ///
    /// Returns the struck leaf surface and the point in that leaf's
    /// coordinates; `None` for a miss. Mirrors
    /// [`Toplevel::surface_at`](crate::Toplevel::surface_at), wrapping
    /// `wlr_layer_surface_v1_surface_at`.
    #[must_use]
    pub fn surface_at(&self, sx: f64, sy: f64) -> Option<(crate::Surface<'_>, f64, f64)> {
        self.surface_at_impl(sys::wlr_layer_surface_v1_surface_at, sx, sy)
    }

    /// As [`surface_at`](Self::surface_at), but restricted to this layer
    /// surface's **popup** tree; wraps
    /// `wlr_layer_surface_v1_popup_surface_at`.
    #[must_use]
    pub fn popup_surface_at(&self, sx: f64, sy: f64) -> Option<(crate::Surface<'_>, f64, f64)> {
        self.surface_at_impl(sys::wlr_layer_surface_v1_popup_surface_at, sx, sy)
    }

    /// Shared body of the two hit-tests, which differ only in which wlroots
    /// walk they call. The walk preamble lives in
    /// [`crate::Surface::walk_surface_at`](crate::Surface::walk_surface_at)
    /// and the null-check/id/handle tail in
    /// [`crate::Surface::finish_surface_at`](crate::Surface::finish_surface_at),
    /// shared with every other `surface_at_impl` in the crate.
    fn surface_at_impl(
        &self,
        walk: unsafe extern "C" fn(
            *mut sys::wlr_layer_surface_v1,
            f64,
            f64,
            *mut f64,
            *mut f64,
        ) -> *mut sys::wlr_surface,
        sx: f64,
        sy: f64,
    ) -> Option<(crate::Surface<'_>, f64, f64)> {
        // SAFETY: the handle's lifetime guarantees the layer surface is live,
        // so it is the root this walk expects; the hit is consumed through
        // `finish_surface_at`, which is what that function's contract takes.
        unsafe {
            let (raw, sub_x, sub_y) =
                crate::Surface::walk_surface_at(self.raw.as_ptr(), walk, sx, sy);
            crate::Surface::finish_surface_at(raw, sub_x, sub_y)
        }
    }

    /// The edge its exclusive zone applies to, if any.
    ///
    /// `None` when the committed exclusive zone is nonpositive or must not be
    /// applied — wlroots' own `WLR_EDGE_NONE` answer; otherwise the anchored
    /// edge wlroots names. Read from the committed state, so it is only
    /// meaningful once the surface has committed (call it from
    /// [`ToplevelHandler::layer_surface_commit`](crate::ToplevelHandler::layer_surface_commit)).
    #[must_use]
    pub fn exclusive_edge(&self) -> Option<crate::Edges> {
        // SAFETY: the handle's lifetime guarantees the layer surface is live;
        // the call only reads its committed state.
        let raw = unsafe { sys::wlr_layer_surface_v1_get_exclusive_edge(self.raw.as_ptr()) };
        // `Edges::from_xdg` decodes the shared `wlr_edges` bit values: `top` =
        // 1, `bottom` = 2, `left` = 4, `right` = 8, `none` = 0.
        let edges = crate::Edges::from_xdg(raw.0);
        if edges.is_empty() { None } else { Some(edges) }
    }
}

/// What wlroots has libwayland call for the requests of a `zwlr_layer_surface_v1`, in the
/// order of the protocol.
#[repr(C)]
struct LayerRequests {
    set_size: unsafe extern "C" fn(*mut Client, *mut Resource, u32, u32),
    set_anchor: unsafe extern "C" fn(*mut Client, *mut Resource, u32),
    set_exclusive_zone: unsafe extern "C" fn(*mut Client, *mut Resource, i32),
    set_margin: unsafe extern "C" fn(*mut Client, *mut Resource, i32, i32, i32, i32),
    set_keyboard_interactivity: unsafe extern "C" fn(*mut Client, *mut Resource, u32),
    get_popup: unsafe extern "C" fn(*mut Client, *mut Resource, *mut Resource),
    ack_configure: unsafe extern "C" fn(*mut Client, *mut Resource, u32),
    destroy: unsafe extern "C" fn(*mut Client, *mut Resource),
    set_layer: unsafe extern "C" fn(*mut Client, *mut Resource, u32),
    set_exclusive_edge: unsafe extern "C" fn(*mut Client, *mut Resource, u32),
}

/// A client made a layer surface. Look at its requests.
pub(crate) unsafe extern "C" fn on_layer_surface_made(
    _: *mut sys::wl_listener,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: linked to the shell's `new_surface`, which carries a live layer surface
    // whose resource was made just before.
    unsafe {
        let resource = (*data.cast::<sys::wlr_layer_surface_v1>()).resource;
        requests::take(resource, c"zwlr_layer_surface_v1", on_layer_request);
    }
}

/// A request of a `zwlr_layer_surface_v1`. It is wlroots', but for a `get_popup` with a
/// popup that was closed. The client need not know of that yet, and wlroots would read
/// what is gone. There is nothing to do for it, as wlroots has it after 0.20.3.
unsafe extern "C" fn on_layer_request(
    implementation: *const std::ffi::c_void,
    target: *mut std::ffi::c_void,
    opcode: u32,
    _: *const sys::wayland_sys::common::wl_message,
    args: *const sys::wayland_sys::common::wl_argument,
) -> std::ffi::c_int {
    // SAFETY: `requests::take` set this for a resource of wlroots' with its own
    // implementation, which are what libwayland hands back. It has checked the opcode
    // and the arguments against the protocol and the version that the client has.
    unsafe {
        let theirs = &*implementation.cast::<LayerRequests>();
        let it = Request::new(target, args);
        let (client, layer) = (it.client, it.resource);
        match opcode {
            0 => (theirs.set_size)(client, layer, it.uint(0), it.uint(1)),
            1 => (theirs.set_anchor)(client, layer, it.uint(0)),
            2 => (theirs.set_exclusive_zone)(client, layer, it.int(0)),
            3 => {
                let (top, right, bottom, left) = (it.int(0), it.int(1), it.int(2), it.int(3));
                (theirs.set_margin)(client, layer, top, right, bottom, left);
            }
            4 => (theirs.set_keyboard_interactivity)(client, layer, it.uint(0)),
            5 if sys::wlr_xdg_popup_from_resource(it.object(0).cast()).is_null() => {}
            5 => (theirs.get_popup)(client, layer, it.object(0)),
            6 => (theirs.ack_configure)(client, layer, it.uint(0)),
            7 => (theirs.destroy)(client, layer),
            8 => (theirs.set_layer)(client, layer, it.uint(0)),
            9 => (theirs.set_exclusive_edge)(client, layer, it.uint(0)),
            _ => {}
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_from_raw_decodes_every_defined_value() {
        assert_eq!(Layer::from_raw(0), Layer::Background);
        assert_eq!(Layer::from_raw(1), Layer::Bottom);
        assert_eq!(Layer::from_raw(2), Layer::Top);
        assert_eq!(Layer::from_raw(3), Layer::Overlay);
    }

    /// The frozen, tested-not-assumed contract: out of range never panics
    /// and always lands on `Overlay`, the "stack it highest, where it can at
    /// least be seen" default this type's own doc argues for.
    #[test]
    fn layer_from_raw_never_panics_and_defaults_out_of_range_to_overlay() {
        for v in [4u32, 5, 255, u32::MAX] {
            assert_eq!(Layer::from_raw(v), Layer::Overlay, "v = {v}");
        }
    }

    /// `wlr_layer_surface_v1_state::anchor` is a plain `u32` in the generated
    /// bindings — wlroots' own header declares the field as `uint32_t`, not
    /// as `enum zwlr_layer_surface_v1_anchor`, so bindgen has no enum type
    /// here to bind and there is no `sys::` constant this test could check
    /// itself against. The bit values below are transcribed from
    /// `wlr-layer-shell-unstable-v1-protocol.h`'s own
    /// `enum zwlr_layer_surface_v1_anchor` (verified by hand against the
    /// generated protocol header this build produced:
    /// `ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP = 1`, `_BOTTOM = 2`, `_LEFT = 4`,
    /// `_RIGHT = 8`) rather than against a symbol, which is the best this
    /// crate can do for a value with no corresponding Rust binding to pin
    /// against. This test exists so a `from_bits` change is at least
    /// self-consistent with the comment even though neither can be checked
    /// against the other automatically.
    #[test]
    fn anchor_from_bits_decodes_each_bit_independently_and_together() {
        assert_eq!(Anchor::from_bits(0), Anchor::default());
        assert_eq!(
            Anchor::from_bits(1),
            Anchor {
                top: true,
                ..Default::default()
            }
        );
        assert_eq!(
            Anchor::from_bits(2),
            Anchor {
                bottom: true,
                ..Default::default()
            }
        );
        assert_eq!(
            Anchor::from_bits(4),
            Anchor {
                left: true,
                ..Default::default()
            }
        );
        assert_eq!(
            Anchor::from_bits(8),
            Anchor {
                right: true,
                ..Default::default()
            }
        );
        // Stretched across the whole output: every bit set at once.
        assert_eq!(
            Anchor::from_bits(1 | 2 | 4 | 8),
            Anchor {
                top: true,
                bottom: true,
                left: true,
                right: true,
            }
        );
    }

    #[test]
    fn dangling_for_test_is_far_outside_the_real_id_space() {
        assert!(LayerSurfaceId::dangling_for_test().0 > u32::MAX as u64);
    }
}
