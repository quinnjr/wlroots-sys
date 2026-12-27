//! Event delivery, and the reentrancy guard that makes it sound.
//!
//! One `&mut S` reaches handlers. wlroots emits signals synchronously from
//! inside API calls, so a handler that destroys an object re-enters dispatch
//! while that `&mut S` is still live — which aliases `&mut` and is undefined
//! behaviour. The dispatcher detects reentrancy and queues the inner event,
//! draining the queue once the outer handler returns.
//!
//! Two consequences fall out of that and are deliberate:
//!
//! 1. Deferred events carry an [`OutputId`], never a handle, because the object
//!    may be destroyed before delivery. Delivery re-resolves and drops silently
//!    if it is gone.
//! 2. Anything wlroots requires the compositor to complete *before* a callback
//!    returns is delivered late when it is deferred, and this crate has no
//!    exemption for it. There is exactly one such path today —
//!    [`crate::OutputHandler::frame`], which wlroots expects to render before
//!    its emission returns — and it is deferred along with everything else.
//!
//!    That is forced, not a shortcut. The exemption would have to deliver
//!    directly while a handler is running, which is precisely the second
//!    `&mut S` this module exists to prevent; a rendering deadline does not
//!    outrank undefined behaviour. So no never-deferred category exists here,
//!    and none can be added without changing the model. `frame`'s own
//!    documentation states the consequence for consumers, and any future path
//!    with the same requirement inherits the same answer.
//!
//! Deferral is only half of what a running handler needs, though. It keeps the
//! `&mut S` unaliased; it does nothing about the *handles* a handler is holding.
//! A handler given `&Output<'h>` cannot let it escape the call, but it can drive
//! the event loop from inside the call — `EventLoop::dispatch` is public, safe,
//! takes `&self`, and any `&Display` yields an `EventLoop` — and wlroots is then
//! free to destroy and free that very output while the handler still holds the
//! handle. No `unsafe` appears anywhere in that sequence. So a second,
//! thread-scoped flag ([`IN_HANDLER`]) records that a handler is on the stack,
//! and `EventLoop::dispatch` refuses while it is set. The lifetime bounds where
//! a handle may travel; this bounds what may happen underneath it.
//!
//! The drain loop below is intentionally unbounded: a handler that queues a
//! new event on every delivery livelocks rather than terminating. That is the
//! correct behaviour for real wlroots traffic (it is bounded by however many
//! objects a compositor can actually destroy in a chain), not an oversight.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use crate::{
    ActivationToken, AxisRelativeDirection, AxisSource, CommittedFields, ConstraintId, CursorShape,
    CursorShapeDevice, DecorationMode, Edges, ForeignToplevelId, GestureId, InputPopupSurfaceId,
    LayerSurfaceId, NodeId, OutputId, PointerAxis, PopupId, PowerMode, SceneOutputId,
    SecurityContext, ServerDecorationMode, ShortcutsInhibitorId, SurfaceId, SwitchId, TabletPadId,
    TabletToolId, ToplevelIcon, ToplevelId, TouchId, TransientSeatId, VirtualKeyboardId,
    VirtualPointerId, WorkspaceRequest,
};
#[cfg(wlr_has_xwayland)]
use crate::{Box2D, XwaylandSurfaceId};

/// An event awaiting delivery.
///
/// Carries ids rather than handles precisely because a deferred event may name
/// an object that no longer exists by the time it is delivered. The one
/// exception is an **owned, reference-counted** payload —
/// [`ToplevelIcon`](crate::ToplevelIcon) — which keeps its own object alive
/// across the deferral, so it is safe to carry even though it is not `Copy`;
/// such a variant is moved through the queue, never duplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    NewOutput(OutputId),
    OutputFrame(OutputId),
    OutputDestroyed(OutputId),

    /// An output state committed. Carries what changed plus wlroots'
    /// timestamp, both copied at emission: the signal's state pointer is
    /// valid only for the emission, while this event may deliver later.
    OutputCommitted(OutputId, CommittedFields, std::time::Duration),
    /// An output was damaged. Carries no region — the damage accumulates in
    /// the output's registry slot (unioned, so coalesced deliveries repaint
    /// everything) and is taken at delivery; an owned `Region` is neither
    /// `Clone` nor `Eq`, so it cannot ride this enum.
    OutputDamaged(OutputId),
    /// An output state is about to commit. Same snapshot rationale as
    /// [`Event::OutputCommitted`]; the state is staged, not yet applied.
    OutputPrecommitted(OutputId, CommittedFields, std::time::Duration),
    /// A client bound the output global. Notification only.
    OutputBound(OutputId),
    /// A client requested an output state change. Carries what was asked
    /// for, not what was applied — applying it is the compositor's call.
    OutputStateRequested(OutputId, CommittedFields),

    /// The runtime's renderer emitted `events.lost`: the GPU was reset and
    /// everything derived from that renderer is invalid.
    ///
    /// Carries nothing, because there is nothing to carry — the run has exactly
    /// one renderer, and wlroots passes the renderer itself as the signal's
    /// data, which this crate must not turn into a handle for the usual reason
    /// (a deferred event may name a dead object).
    RendererLost,

    /// A renderer that `Runtime::replace_renderer` made is in use.
    RendererReplaced(crate::RendererKind),

    /// An fd source is ready. Carries the readiness mask rather than a
    /// [`Readiness`](crate::Readiness) to keep the public type out of this
    /// private enum.
    FdReady(crate::SourceId, u32),

    NewToplevel(ToplevelId),
    ToplevelInitialCommit(ToplevelId),
    ToplevelMapped(ToplevelId),
    ToplevelUnmapped(ToplevelId),
    ToplevelTitleChanged(ToplevelId),
    ToplevelDestroyed(ToplevelId),

    /// A client assigned or cleared this toplevel's icon. Carries the owned,
    /// reference-counted icon — see the enum's own doc for why this one variant
    /// is not `Copy` — which stays alive across a deferred delivery.
    ToplevelIconChanged(ToplevelId, Option<ToplevelIcon>),
    /// A client set this toplevel's persistence tag. The string is copied at
    /// emission time; wlroots does not store it, so it cannot be re-read at
    /// delivery.
    ToplevelTagChanged(ToplevelId, Option<String>),
    /// A client set this toplevel's human-readable description. As
    /// [`Event::ToplevelTagChanged`].
    ToplevelDescriptionChanged(ToplevelId, Option<String>),

    /// A client requested (un)maximize. The bool is the requested state —
    /// read from `wlr_xdg_toplevel::requested.maximized` at emission time,
    /// not re-read at delivery, so a deferred event still reports what the
    /// client actually asked for.
    RequestMaximize(ToplevelId, bool),
    /// As `RequestMaximize`, for `requested.fullscreen`.
    RequestFullscreen(ToplevelId, bool),
    /// The client asked to be minimized. There is no request for the opposite.
    RequestMinimize(ToplevelId),
    /// Interactive move. Seat and serial are not carried — see
    /// `ToplevelHandler::request_move`'s own doc for why.
    RequestMove(ToplevelId),
    /// Interactive resize. As `RequestMove`, minus the edges the client
    /// reported dragging.
    RequestResize(ToplevelId, Edges),

    /// The client asked for a window menu at a surface-local point
    /// (`xdg_toplevel.show_window_menu`). `x`/`y` are read from the
    /// show-window-menu event's payload at emission time, so a deferred event
    /// still reports the point the client actually asked about. Seat and
    /// serial are deliberately not carried, matching `RequestMove`.
    RequestShowWindowMenu(ToplevelId, i32, i32),

    /// The client asked for a decoration mode on a toplevel's
    /// `zxdg_toplevel_decoration_v1`. The `Option<DecorationMode>` is read
    /// from `wlr_xdg_toplevel_decoration_v1::requested_mode` at emission
    /// time — see [`crate::decoration::requested_preference`] — not re-read
    /// at delivery, so a deferred event still reports what the client
    /// actually asked for.
    RequestDecorationMode(ToplevelId, Option<DecorationMode>),
    /// The client made a `zxdg_toplevel_decoration_v1` for a toplevel.
    DecorationCreated(ToplevelId),
    /// That object is gone, and the toplevel is not.
    DecorationDestroyed(ToplevelId),
    /// The mode by the KDE protocol is this now, as of the emission, or there
    /// is no object of it any more.
    ServerDecorationChanged(ToplevelId, Option<ServerDecorationMode>),

    /// A tracked `wlr_surface` committed. Carries only its id — the commit
    /// state itself is read back through [`Surface`](crate::Surface) at
    /// delivery, and a surface destroyed between queueing and delivery simply
    /// misses rather than naming freed memory.
    SurfaceCommitted(SurfaceId),
    /// A tracked surface has a buffer and should be displayed.
    SurfaceMapped(SurfaceId),
    /// A tracked surface should no longer be displayed. Not destruction — a
    /// surface can unmap and map again, keeping its id.
    SurfaceUnmapped(SurfaceId),
    /// A tracked surface is gone. Only the id, because there is no longer an
    /// object to borrow.
    SurfaceDestroyed(SurfaceId),
    /// A new child sub-surface was added to `parent`'s current state, which
    /// wlroots signals once per surface via `wlr_surface.events.new_subsurface`.
    /// Carries both ids so a handler can tell which tree it belongs to.
    SubsurfaceCreated(SurfaceId, SurfaceId),

    NewLayerSurface(LayerSurfaceId),
    /// Fires on **every** commit of a layer surface's underlying
    /// `wlr_surface`, not only the first — unlike `ToplevelInitialCommit`,
    /// wlr-layer-shell surfaces routinely change their anchor, margins or
    /// exclusive zone after mapping and a compositor needs to see each one.
    LayerSurfaceCommit(LayerSurfaceId),
    LayerSurfaceMapped(LayerSurfaceId),
    LayerSurfaceUnmapped(LayerSurfaceId),
    LayerSurfaceDestroyed(LayerSurfaceId),

    /// A client created an `xdg_popup`. The parent is not carried: it is
    /// recorded in the runtime's own table at announcement time and read back
    /// through [`Runtime::popup`](crate::Runtime::popup), for the reason this
    /// enum carries ids and never handles — a deferred event may name an object
    /// that no longer exists by the time it is delivered.
    NewPopup(PopupId),
    /// The popup's first commit, where xdg-shell requires an answer.
    PopupInitialCommit(PopupId),
    PopupMapped(PopupId),
    PopupUnmapped(PopupId),
    /// The client sent `xdg_popup.reposition`.
    PopupReposition(PopupId),
    PopupDestroyed(PopupId),

    /// An observed scene buffer node is now displayed on a scene output.
    SceneBufferOutputEnter(NodeId, SceneOutputId),
    /// An observed scene buffer node is no longer displayed on a scene output.
    SceneBufferOutputLeave(NodeId, SceneOutputId),
    /// The set of outputs an observed scene buffer node is displayed on
    /// changed.
    ///
    /// Carries no payload beyond the node, deliberately. wlroots hands the
    /// signal a C array that is valid only for the emission, so the set is
    /// snapshotted at emission time into the runtime and
    /// [`Runtime::scene_buffer_active_outputs`](crate::Runtime::scene_buffer_active_outputs)
    /// reads it back at delivery — see that method's own doc for what a
    /// deferred delivery therefore reports.
    SceneBufferOutputsUpdate(NodeId),
    /// An observed scene buffer node was sampled while rendering a scene
    /// output. The bool is whether it was scanned out directly.
    SceneBufferOutputSample(NodeId, SceneOutputId, bool),
    /// An observed scene buffer node's own `frame_done` fired. The duration is
    /// the timestamp wlroots named, read at emission time.
    SceneBufferFrameDone(NodeId, SceneOutputId, std::time::Duration),

    Key {
        /// Its number in the `key_queue`. `None` if no client is told of it.
        queued: Option<u64>,
        keycode: u32,
        keysym: u32,
        modifiers_raw: u32,
        pressed: bool,
        time_msec: u32,
    },
    /// Coordinates are thousandths of a pixel in an `i64` rather than `f64`:
    /// `Event` derives `Eq` (this module's own reentrancy tests compare it
    /// with `assert_eq!`), and an `f64` field would force that derive off,
    /// since `f64` implements neither `Eq` nor `Hash`. Delivery converts
    /// back (`x_milli as f64 / 1000.0`); sub-milli-pixel precision has no
    /// consumer.
    PointerMotion {
        x_milli: i64,
        y_milli: i64,
        time_msec: u32,
    },
    PointerButton {
        x_milli: i64,
        y_milli: i64,
        button: u32,
        pressed: bool,
        time_msec: u32,
    },

    /// A scroll. `delta_milli` is thousandths of a pixel, for exactly the
    /// reason `x_milli` is (see [`Event::PointerMotion`]): `Event` derives
    /// `Eq`, and one `f64` field would take that derive away from every
    /// variant. `delta_discrete` is already an integer on the wire — a
    /// notched wheel's 120-per-detent value — and is carried as one.
    PointerAxis {
        x_milli: i64,
        y_milli: i64,
        axis: PointerAxis,
        delta_milli: i64,
        delta_discrete: i32,
        source: AxisSource,
        relative_direction: AxisRelativeDirection,
        time_msec: u32,
    },

    /// Unaccelerated relative motion for one pointer motion: the raw device
    /// deltas, independent of the absolute cursor. `dx_milli`/`dy_milli` are
    /// thousandths of a logical pixel, for exactly the reason `x_milli` is
    /// (see [`Event::PointerMotion`]): `Event` derives `Eq`, and `f64`
    /// fields would take that derive away. Emitted after the motion's
    /// relative-pointer forward was offered (a no-op with no manager), so
    /// observers see the settled outcome rather than a half-applied one.
    RelativeMotion {
        dx_milli: i64,
        dy_milli: i64,
        time_msec: u32,
    },

    /// A pointer constraint committed — the client (re)set its region and the
    /// crate settled it. Carries the crate's own [`ConstraintId`] handle for
    /// it — an opaque, `Copy`/`Eq` id (its wrapped value is the constraint's
    /// address), so it rides the `Eq` `Event` like every other id. A
    /// deferred delivery may name a constraint destroyed in between; like
    /// `InputMethodPopupDestroyed`, the id then only tells the handler
    /// *which* constraint committed.
    PointerConstraintCommitted(ConstraintId),

    /// A pointer gesture began — a swipe, pinch or hold the hardware pointer
    /// announced. Carries the crate's own [`GestureId`] handle — an opaque,
    /// `Copy`/`Eq` id (its wrapped value is the announcing pointer's
    /// address), so it rides the `Eq` `Event` like every other id. The
    /// begin forward to gesture clients has already gone out by the time this
    /// is emitted. A deferred delivery may name a pointer whose device went
    /// away in between; the id then only tells the handler *which* pointer
    /// the gesture was on.
    ///
    /// With no gestures manager or no seat the forward is skipped and this
    /// event still fires: that is specified degraded behaviour, not a bug —
    /// shell-side gesture mapping works without gesture clients, on the same
    /// terms as [`GesturePhase`](crate::runtime::GesturePhase)'s own
    /// documentation.
    GestureBegan(GestureId),

    /// A pointer gesture ended — completed or cancelled. Same shape as
    /// `GestureBegan`: the end forward has already gone out, and a deferred
    /// delivery may name a pointer whose device went away in between. As
    /// there, a skipped forward (no manager or seat) still emits: shell-only
    /// handling, by specification.
    GestureEnded(GestureId),

    /// A touch point went down — a finger landed. Carries the crate's own
    /// [`TouchId`] handle for it — the wire `touch_id`, so it rides the
    /// `Eq` `Event` like every other id, and so a handler can match
    /// this down to its later up. The down forward to the touch client has
    /// already gone out by the time this is emitted. Emitted only when the
    /// down found a surface to land on; a touch over no surface creates no
    /// point and announces nothing.
    TouchDown(TouchId),

    /// A touch point went up — the finger lifted. Same shape as `TouchDown`:
    /// the up forward has already gone out (removing the point), and the id
    /// names the point that went up. A deferred delivery may name a point
    /// already gone; like `InputMethodPopupDestroyed`, the id then only
    /// tells the handler *which* point the up was for. Write this so an
    /// unknown id is harmless.
    ///
    /// When the device died mid-gesture the forward is skipped and only this
    /// event clears the point; an up for an id never announced emits
    /// nothing at all.
    TouchUp(TouchId),

    /// A touch gesture was cancelled wholesale — the compositor's cue to
    /// clear any in-flight touch state. Carries nothing: the cancel names no
    /// single point (the hardware event's `touch_id` drove the client
    /// forward, which has already gone out), on the same "carry nothing"
    /// terms as `InputMethodCommitted`.
    TouchCancelled,

    /// The last explicit grab on the seat's pointer and keyboard is over.
    GrabEnded,

    /// A switch toggled — a lid closed or opened, tablet mode engaged or
    /// left. Carries the crate's own [`SwitchId`] handle for the device and
    /// the position it toggled to (`true` is on), both read at emission
    /// time, so a deferred delivery still reports the transition that
    /// actually happened. There is no client forward for switches — no
    /// protocol carries them — so this and the recorded
    /// [`SwitchState`](crate::SwitchState) are the whole of a toggle's
    /// observable effect.
    SwitchToggled(SwitchId, bool),

    /// The session's lock state changed. Carries the new state — `true` when a
    /// locker takes a lock, `false` only on a genuine unlock. Never emitted
    /// with `false` on the "locker died without unlocking" path: the session
    /// stays locked there, so no state change is announced. The bool is read
    /// at emission time (the crate has already applied the state change
    /// synchronously by then), so a deferred delivery still reports the
    /// transition that actually happened.
    SessionLockChanged(bool),

    /// Whether every output that is on shows the session lock changed, since the
    /// handler was last told. Emitted between two turns of the loop.
    SessionLockPresented(bool),

    /// A client asked to change the cursor image via
    /// `wp_cursor_shape_device_v1.set_shape`. Carries the device kind, the
    /// serial the client supplied, and the requested shape — all read at
    /// emission time from `wlr_cursor_shape_manager_v1_request_set_shape_event`,
    /// which does not outlive the callback that receives it, so nothing here
    /// is re-read at delivery.
    RequestSetShape(CursorShapeDevice, u32, CursorShape),

    /// A client asked, via `xdg_activation_v1.activate`, that a surface be
    /// given focus. The `Option<ToplevelId>` is the target surface
    /// (`wlr_xdg_activation_v1_request_activate_event::surface`), resolved to
    /// this crate's own id — `None` when it names no tracked toplevel. The
    /// [`ActivationToken`] is read from the event's own token at emission
    /// time, not re-read at delivery, since the token may be destroyed
    /// (`xdg_activation_token_v1.destroy`) before a deferred delivery runs.
    RequestActivate(Option<ToplevelId>, ActivationToken),

    /// A client asked, via `xdg_system_bell_v1.ring`, that the compositor ring
    /// the system bell. Carries the surface the client associated with the
    /// request, resolved to this crate's own id at emission time — or `None`
    /// when the client named no surface, or named one this crate does not
    /// track. Nothing is re-read at delivery: the event's fields are pointers
    /// that do not outlive the callback.
    ///
    /// Privileged: gate the `xdg_system_bell_v1` global — see the rule in
    /// [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    SystemBellRing(Option<SurfaceId>),

    /// A client asked, through `zwlr_foreign_toplevel_management_v1`, to
    /// activate an exported toplevel. Carries the crate's own
    /// [`ForeignToplevelId`] handle for the export the compositor owns. The
    /// client's seat is deliberately not carried — this crate has no seat id,
    /// and focus policy is the compositor's.
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ForeignToplevelActivate(ForeignToplevelId),
    /// A client asked that an exported toplevel be closed.
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ForeignToplevelClose(ForeignToplevelId),
    /// A client asked to (un)maximize an exported toplevel; the bool is the
    /// requested target, read at emission time.
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ForeignToplevelMaximize(ForeignToplevelId, bool),
    /// A client asked to (un)minimize an exported toplevel; as
    /// [`Event::ForeignToplevelMaximize`].
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ForeignToplevelMinimize(ForeignToplevelId, bool),
    /// A client asked to (un)fullscreen an exported toplevel; as
    /// [`Event::ForeignToplevelMaximize`].
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ForeignToplevelFullscreen(ForeignToplevelId, bool),
    /// A client set a rectangle on one of an exported toplevel's surfaces. The
    /// surface is resolved to this crate's own id at emission time (`None` when
    /// untracked); the rectangle is copied.
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ForeignToplevelSetRectangle(ForeignToplevelId, Option<SurfaceId>, i32, i32, i32, i32),

    /// A client committed a batch of `ext_workspace_v1` requests. The batch is
    /// copied into owned [`WorkspaceRequest`]s at emission time, because the
    /// wlroots request list is freed the instant the commit emission returns;
    /// a deferred delivery still carries what the client asked for.
    ///
    /// The ids in the batch are wlroots addresses, valid only while their
    /// handles are alive: consume the batch before destroying or recreating
    /// any workspace or group it names, and never match its ids against
    /// handles created after this emission — a recreated handle may reuse a
    /// freed address.
    ///
    /// Entries that named a workspace destroyed before the commit drained
    /// arrive as [`WorkspaceRequest::Stale`](crate::WorkspaceRequest::Stale)
    /// rather than being dropped — as does any unknown request discriminant —
    /// so an all-stale batch is distinguishable from an empty commit.
    ///
    /// Privileged: gate the `ext_workspace_manager_v1` global — see the rule in
    /// [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    WorkspaceCommit(Vec<WorkspaceRequest>),

    /// A sandbox client committed a `wp_security_context_v1`. The metadata is
    /// copied out of wlroots' state at emission time, so the owned
    /// [`SecurityContext`] may be delivered later and outlives the client that
    /// produced it. The committing-client identity travels with it
    /// ([`SecurityContext::committing_client`](crate::SecurityContext::committing_client)):
    /// the metadata strings are a self-asserted claim, so correlate before
    /// trusting — see [`SecurityContext`](crate::SecurityContext)'s docs for
    /// the trust model.
    SecurityContextCommitted(SecurityContext),

    /// A `zwlr_gamma_control_manager_v1` client set a gamma ramp for an
    /// output. Notification only — wlroots' own scene integration (wired in
    /// [`crate::Runtime::create_gamma_control_manager`]) has already applied
    /// the ramp, or signalled `failed`, by the time this is emitted; see
    /// [`crate::OutputHandler::gamma_control_changed`]'s own doc for why
    /// there is nothing left here for a handler to *do*.
    GammaControlChanged(OutputId),

    /// A client requested an output power mode. Carries what was asked for,
    /// not what was applied: acting on it (disabling the output, say) is
    /// the compositor's call, made with its own commit. Both fields are
    /// owned scalars copied at emission.
    OutputPowerModeRequested(OutputId, PowerMode),

    /// An input-method created a `zwp_input_method_v2` candidate popup surface.
    /// Carries the crate's own [`InputPopupSurfaceId`] handle for it — an
    /// opaque, `Copy`/`Eq` id (its wrapped value is the popup's destroy-listener
    /// address), so it rides the `Eq` `Event` like every other id and a
    /// deferred delivery names the same popup the creation announced. The entry
    /// is recorded in the runtime table before this is emitted, so the handle
    /// resolves at delivery unless the popup was destroyed in between.
    InputMethodPopupCreated(InputPopupSurfaceId),
    /// An input-method's candidate popup surface was destroyed. Carries the
    /// [`InputPopupSurfaceId`] that named it — read at emission time, since the
    /// crate has already evicted the entry and torn down its scene node by then,
    /// so the id is stale for resolution and serves only to tell the handler
    /// *which* popup went away.
    InputMethodPopupDestroyed(InputPopupSurfaceId),
    /// A tracked input-method candidate popup surface needs re-placing: the
    /// focused text-input committed, so the cursor rectangle the compositor
    /// placed the popup against may have moved. Carries the crate's own
    /// [`InputPopupSurfaceId`] — an opaque, `Copy`/`Eq` id like every other id
    /// here. One is emitted per tracked popup, after the relay to the
    /// input-method has settled, so observers see a finished forward rather
    /// than a half-applied one. A deferred delivery may name a popup destroyed
    /// in between; like `InputMethodPopupDestroyed`, the id then only tells
    /// the handler *which* popup the reposition was for.
    InputMethodPopupRepositioned(InputPopupSurfaceId),

    /// The bound input-method committed. Carries no data — the committed
    /// generation is read back from the live input-method via
    /// [`Runtime::committed_ime_state`](crate::Runtime::committed_ime_state)
    /// instead (the same "carry nothing, resolve at delivery" shape
    /// `OutputConfigurationApplied` uses). Emitted once per commit, after the
    /// relay to the focused text-input has settled, so observers see a
    /// finished forward rather than a half-applied one.
    InputMethodCommitted,

    /// The bound input-method deactivated. Carries no data — a deactivate
    /// names no generation, so there is nothing to snapshot; it is purely the
    /// compositor's cue to hide whatever overlay the committed state was
    /// showing. Emitted once per deactivate, after the `deactivate` + `done`
    /// sends have settled, so observers see a finished transition rather
    /// than a half-applied one (the same "carry nothing" shape
    /// `InputMethodCommitted` uses).
    InputMethodDeactivated,

    /// A shortcuts inhibitor's active state was announced. Carries the
    /// inhibitor id and the new state — read at emission time, so a deferred
    /// delivery still reports the transition that actually happened. The id
    /// is the inhibitor's destroy-listener address (FIX-3): the destroy
    /// signal names a surface, not the inhibitor, so a deferred destroy
    /// still tells the handler *which* inhibitor went away. Creation
    /// announces the birth state (activated at once when the inhibitor
    /// names the focused surface, inactive otherwise); destroy announces
    /// `false`.
    ShortcutsInhibitorToggled(ShortcutsInhibitorId, bool),

    /// A tablet tool did something — proximity, motion, tip or button. The
    /// id is the hardware tool's address (FIX-3): every tool signal carries
    /// its tool in the event, so identity never depends on a signal `data`.
    /// Payloads the tool reports (pressure, tilt, position) cannot ride in an
    /// `Eq` enum and are not snapshotted: this is the compositor's
    /// cue that traffic happened, and client-bound forwarding goes through
    /// the tool's `wlr_tablet_v2_tablet_tool`, driven separately.
    TabletToolUpdate(TabletToolId),

    /// A tablet pad did something — button, ring or strip. The id is the
    /// hardware pad's address (FIX-3); like `TabletToolUpdate`, notification
    /// only, with client-bound feedback driven separately.
    TabletPadUpdate(TabletPadId),

    /// A client injected a virtual keyboard. Carries the crate's own
    /// [`VirtualKeyboardId`] handle for it — minted from the `data` object
    /// the manager's `new_virtual_keyboard` signal carried, so it rides the
    /// `Eq` `Event` like every other id. The entry is recorded in
    /// the runtime table before this is emitted, so the handle resolves at
    /// delivery unless the device was destroyed in between; like
    /// `InputMethodPopupDestroyed`, the id then only tells the handler
    /// *which* keyboard the announcement was for.
    VirtualKeyboardCreated(VirtualKeyboardId),

    /// A client injected a virtual pointer. Same shape as
    /// `VirtualKeyboardCreated`: the id is minted from the event `data` the
    /// manager's `new_virtual_pointer` signal carried.
    VirtualPointerCreated(VirtualPointerId),

    /// A client asked for a seat of its own. Carries the crate's own
    /// [`TransientSeatId`] handle for the *pending request* — minted from
    /// the `data` object the manager's `create_seat` signal carried. The
    /// compositor answers with
    /// [`Runtime::ready_transient_seat`](crate::Runtime::ready_transient_seat)
    /// or refuses with
    /// [`Runtime::destroy_transient_seat`](crate::Runtime::destroy_transient_seat);
    /// either consumes the entry, so a deferred delivery may name a request
    /// already answered — the id then only tells the handler *which*
    /// request the announcement was for. Write this so an unknown id is
    /// harmless.
    TransientSeatRequested(TransientSeatId),

    /// A client's `zwlr_output_manager_v1` configuration was applied. Carries
    /// no data — the owned `Vec<AppliedHead>` payload cannot ride in an `Eq`
    /// enum, so it is staged in
    /// [`Session::applied_heads`](crate::backend) instead and popped, FIFO,
    /// when this marker is delivered. One marker is emitted per pushed payload,
    /// in the same order, so the pairing holds even under deferral (which does
    /// not actually happen for this event — a client apply is dispatched at top
    /// level, never from inside a handler — but the queue keeps it sound if it
    /// ever did).
    OutputConfigurationApplied,

    /// Xwayland's X server came up and its `xwm` is running. Carries no
    /// payload: delivery reads the `DISPLAY` name back from the live
    /// `wlr_xwayland` (the same "carry nothing, resolve at delivery" shape
    /// `OutputConfigurationApplied` and the scene-buffer-outputs events use).
    #[cfg(wlr_has_xwayland)]
    XwaylandReady,

    /// A new `wlr_xwayland_surface` (X11 window) was announced. No content
    /// surface yet — see [`crate::ToplevelHandler::new_xwayland_surface`].
    #[cfg(wlr_has_xwayland)]
    NewXwaylandSurface(XwaylandSurfaceId),
    /// A `wlr_surface` was attached to the X11 window; the crate has built its
    /// scene node.
    #[cfg(wlr_has_xwayland)]
    XwaylandSurfaceAssociate(XwaylandSurfaceId),
    /// The X11 window's `wlr_surface` went away; the crate tore its scene node
    /// down. The window may re-associate.
    #[cfg(wlr_has_xwayland)]
    XwaylandSurfaceUnassociate(XwaylandSurfaceId),
    /// The associated surface committed a buffer and should be displayed.
    #[cfg(wlr_has_xwayland)]
    XwaylandSurfaceMapped(XwaylandSurfaceId),
    /// The window's buffer went away; it should not be displayed. Not
    /// destruction — it may map again.
    #[cfg(wlr_has_xwayland)]
    XwaylandSurfaceUnmapped(XwaylandSurfaceId),
    /// The X11 window was destroyed.
    #[cfg(wlr_has_xwayland)]
    XwaylandSurfaceDestroyed(XwaylandSurfaceId),
    /// The window's `_NET_WM_NAME`/`WM_NAME` changed.
    #[cfg(wlr_has_xwayland)]
    XwaylandTitleChanged(XwaylandSurfaceId),
    /// The window's `WM_CLASS` changed.
    #[cfg(wlr_has_xwayland)]
    XwaylandClassChanged(XwaylandSurfaceId),
    /// The window's `_MOTIF_WM_HINTS` were read.
    #[cfg(wlr_has_xwayland)]
    XwaylandDecorationsChanged(XwaylandSurfaceId),
    /// The X11 client asked to move/resize itself. The box is the requested
    /// geometry, read at emission time (an X11 configure request carries its
    /// x/y/w/h inline), so a deferred delivery still reports what was asked.
    #[cfg(wlr_has_xwayland)]
    XwaylandRequestConfigure(XwaylandSurfaceId, Box2D),
    /// The X11 client asked to begin an interactive move (`_NET_WM_MOVERESIZE`).
    #[cfg(wlr_has_xwayland)]
    XwaylandRequestMove(XwaylandSurfaceId),
    /// The X11 client asked to begin an interactive resize; the [`Edges`] name
    /// the edge or corner being dragged.
    #[cfg(wlr_has_xwayland)]
    XwaylandRequestResize(XwaylandSurfaceId, crate::Edges),
    /// The X11 client asked to (un)maximize itself; the bool is the requested
    /// state, read from the window at emission time.
    #[cfg(wlr_has_xwayland)]
    XwaylandRequestMaximize(XwaylandSurfaceId, bool),
    /// The X11 client asked to enter or leave fullscreen; the bool is the
    /// requested state, read from the window at emission time.
    #[cfg(wlr_has_xwayland)]
    XwaylandRequestFullscreen(XwaylandSurfaceId, bool),
    /// The X11 client asked to (un)minimize itself; the bool is carried inline
    /// by the X11 minimize event.
    #[cfg(wlr_has_xwayland)]
    XwaylandRequestMinimize(XwaylandSurfaceId, bool),
    /// The X11 client asked to be activated (`_NET_ACTIVE_WINDOW`).
    #[cfg(wlr_has_xwayland)]
    XwaylandRequestActivate(XwaylandSurfaceId),
    /// The window flipped its override-redirect flag. The bool is the new
    /// value, read at emission time.
    #[cfg(wlr_has_xwayland)]
    XwaylandOverrideRedirectChanged(XwaylandSurfaceId, bool),
}

thread_local! {
    /// Set while a handler is running anywhere on this thread.
    ///
    /// Distinct from [`Dispatcher::in_dispatch`], which is per-dispatcher and
    /// decides *deferral*. This one is thread-scoped and decides *refusal*: it
    /// is what [`crate::EventLoop::dispatch`] consults, and that entry point
    /// has no dispatcher to ask. See [`HandlerGuard`].
    static IN_HANDLER: Cell<bool> = const { Cell::new(false) };
}

/// Whether a handler is currently running on this thread.
///
/// The one fact that makes a borrowed handle's validity window enforceable.
/// A handler is handed `&Output<'h>`, whose `'h` stops it escaping the call —
/// but not from driving the event loop *within* the call, which lets wlroots
/// free the very output the handler is still holding. Nothing about that needs
/// `unsafe`: [`crate::EventLoop::dispatch`] is public, safe, takes `&self`, and
/// an `EventLoop` is re-derivable from any `&Display` a handler's own state
/// happens to hold. So the handle's lifetime cannot be the whole argument, and
/// this flag supplies the rest: while it is set, the event loop refuses to be
/// driven, so no wlroots code that could free a live handle's object runs.
///
/// The other half of the argument is that the flag is thread-local: it only
/// closes this hole because `Display`, `EventLoop`, `Backend`, and `Output`
/// are all `!Send`/`!Sync`, so a handler cannot move one to another thread
/// and find the flag clear there. That currently holds incidentally, from
/// `NonNull` and `PhantomData<&Display>` fields, not from any explicit
/// assertion on those types besides the compile-time check pinning it
/// elsewhere in the crate.
pub(crate) fn in_handler() -> bool {
    IN_HANDLER.get()
}

thread_local! {
    /// Set while a handler *delivery* is running on this thread.
    ///
    /// Narrower than [`IN_HANDLER`], which any borrow guard also raises. Only
    /// [`HandlerGuard`] sets this one, so it answers "could a handler be
    /// holding a [`BorrowedFd`](std::os::fd::BorrowedFd) this crate handed
    /// it", which is a different question from "could a handle be live".
    ///
    /// [`crate::Runtime::remove_fd`] needs the narrow one. It defers the
    /// `OwnedFd`'s close when a handler might still be reading the
    /// descriptor, and the deferred queue is drained per-turn by a run. Asking
    /// `in_handler()` made a scene borrow taken with no run on the stack — the
    /// ordinary way to inspect the scene by id — look like a delivery, so
    /// `rt.with_node(id, |_| rt.remove_fd(src))` queued the fd against a drain
    /// that was never going to happen and leaked it for the process's life.
    /// A borrow guard cannot be holding an fd borrow: the fd borrow only
    /// exists for the duration of a `fd_ready` call, and that is exactly what
    /// raises this flag.
    static IN_DELIVERY: Cell<bool> = const { Cell::new(false) };
}

/// Whether a handler delivery — not merely a borrow guard — is on this
/// thread's stack. See [`IN_DELIVERY`].
pub(crate) fn in_delivery() -> bool {
    IN_DELIVERY.get()
}

thread_local! {
    /// The `wl_display` pointer (as `usize`) [`crate::Backend::run_all`] is
    /// currently driving, or `0` when no `run_all` call is on this thread's
    /// stack.
    ///
    /// Set for the duration of `run_all` only — [`crate::Backend::run`]
    /// (the `OutputHandler`-only entry point) has no `Display` to record,
    /// so it leaves this at whatever an outer `run_all` left it at (`0` if
    /// none). This is what lets [`crate::Runtime`]'s graphics-touching
    /// entry points assert they are being driven by the same `Display`
    /// [`crate::Runtime::init_graphics`] was pinned to: read this once,
    /// compare against the pinned value, and only assert when this reads
    /// nonzero — a `0` means "no live `run_all` to compare against", not
    /// "the display matches", so it is skipped rather than treated as
    /// agreement.
    static CURRENT_DISPLAY: Cell<usize> = const { Cell::new(0) };
}

/// The display [`CURRENT_DISPLAY`] currently names, or `None` if no
/// `run_all` call is on this thread's stack right now.
pub(crate) fn current_display() -> Option<usize> {
    let raw = CURRENT_DISPLAY.get();
    if raw == 0 { None } else { Some(raw) }
}

/// Records `display` in [`CURRENT_DISPLAY`] for the life of the guard,
/// restoring whatever was there before on drop — the same "restore, don't
/// clear" shape [`HandlerGuard`] uses, and for the same reason: a nested
/// `run_all` (there is no such call today, but this costs nothing to keep
/// correct) must not let an inner call's drop erase an outer call's still-
/// live pin.
pub(crate) struct DisplayPinGuard {
    previous: usize,
}

impl DisplayPinGuard {
    /// `display` is `None` for [`crate::Backend::run`], which has no
    /// `Display` to pin — the guard still restores whatever was already
    /// recorded on drop, it just does not overwrite it with anything new.
    pub(crate) fn enter(display: Option<usize>) -> Self {
        let previous = CURRENT_DISPLAY.get();
        if let Some(display) = display {
            CURRENT_DISPLAY.set(display);
        }
        DisplayPinGuard { previous }
    }
}

impl Drop for DisplayPinGuard {
    fn drop(&mut self) {
        CURRENT_DISPLAY.set(self.previous);
    }
}

/// Marks a handler as running, on both the per-dispatcher and the thread-wide
/// flag, and clears both on every exit path.
///
/// A guard rather than paired assignments so that an unwind out of `deliver`
/// cannot leave either flag stuck — a stuck [`IN_HANDLER`] would wedge the
/// event loop shut for the rest of the thread's life. This is the same shape,
/// and for the same reason, as `Backend`'s `ReentryGuard`; the two are
/// deliberately separate because they guard different windows. `ReentryGuard`
/// spans a whole `Backend::run` call and refuses a second `run`; this spans one
/// handler delivery and refuses the loop being driven from inside it. Neither
/// can subsume the other: `run` legitimately dispatches the loop (outside any
/// handler), and a handler legitimately runs with no `run` on the stack at all
/// once a future entry point delivers events some other way.
struct HandlerGuard<'a> {
    in_dispatch: &'a Cell<bool>,

    /// As `previous`, for [`IN_DELIVERY`] — the narrower flag that says a
    /// delivery specifically, rather than any borrow guard, is on the stack.
    previous_delivery: bool,

    /// What [`IN_HANDLER`] read on the way in, restored rather than cleared on
    /// the way out. Today it is always `false` — a second dispatcher on one
    /// thread is what `Backend::run`'s `ReentryGuard` refuses — but restoring
    /// costs nothing and means a nested guard cannot reopen the loop while an
    /// outer handler is still running, which clearing unconditionally would.
    previous: bool,
}

impl<'a> HandlerGuard<'a> {
    fn enter(in_dispatch: &'a Cell<bool>) -> Self {
        in_dispatch.set(true);
        let previous = IN_HANDLER.replace(true);
        let previous_delivery = IN_DELIVERY.replace(true);
        HandlerGuard {
            in_dispatch,
            previous,
            previous_delivery,
        }
    }
}

impl Drop for HandlerGuard<'_> {
    fn drop(&mut self) {
        IN_HANDLER.set(self.previous);
        IN_DELIVERY.set(self.previous_delivery);
        self.in_dispatch.set(false);
    }
}

/// Marks an `extern "C"` frame that runs consumer code but is not a
/// [`Dispatcher`] delivery.
///
/// [`HandlerGuard`] needs a dispatcher to set its per-dispatcher flag, and some
/// callbacks have none: `render::sync`'s timeline waiter is invoked by
/// libwayland from inside `wl_event_loop_dispatch`, with a plain closure and no
/// `&mut S` anywhere. Deferral is therefore not the question — there is no
/// second `&mut S` to alias — but *refusal* still is, because the closure can
/// hold a `&Display` and drive the loop from underneath the dispatch that is
/// running it.
///
/// So this sets [`IN_HANDLER`], and restores rather than clears it for the same
/// reason `HandlerGuard` does: a frame nested inside a real handler delivery
/// must not reopen the loop when it returns.
///
/// It also raises [`FOREIGN_FRAMES`], which is what makes scene destroys and
/// insertions refuse. Seven of the eight sites that enter one of these
/// happened to pair it with a `NodeBorrowGuard`, and that pairing — not this
/// type — was doing that work; `render::sync`'s timeline waiter is the eighth
/// and had no runtime to raise a guard on. So a callback there could commit a
/// scene output, have wlroots emit `output_sample` per observed node,
/// and — because no dispatcher is in dispatch — see that delivered
/// synchronously into a handler that destroys a node mid-commit, which wlroots
/// asserts on. Carrying the refusal here covers that site and every future one
/// without anybody remembering the pairing.
pub(crate) struct ForeignFrame {
    previous: bool,
}

impl ForeignFrame {
    pub(crate) fn enter() -> ForeignFrame {
        FOREIGN_FRAMES.set(FOREIGN_FRAMES.get() + 1);
        ForeignFrame {
            previous: IN_HANDLER.replace(true),
        }
    }
}

impl Drop for ForeignFrame {
    fn drop(&mut self) {
        IN_HANDLER.set(self.previous);
        FOREIGN_FRAMES.set(FOREIGN_FRAMES.get() - 1);
    }
}

thread_local! {
    /// How many [`ForeignFrame`]s are on this thread's stack.
    ///
    /// A count rather than a flag because these nest: a timeline callback that
    /// commits a scene output enters one, and the scene borrows the commit
    /// path takes enter more.
    ///
    /// Thread-local rather than per-runtime because the frame is entered from
    /// `extern "C"` callbacks that have no runtime to hand. That makes it
    /// conservative — a foreign frame refuses scene mutation on *every*
    /// runtime on the thread, not just the one involved. With `Runtime` being
    /// `!Send` and a compositor having one, that costs nothing real, and
    /// erring toward refusal is the right direction for a guard whose failure
    /// mode is a use-after-free inside wlroots' own iteration.
    static FOREIGN_FRAMES: Cell<usize> = const { Cell::new(0) };
}

/// Whether wlroots is running consumer code from inside one of its own calls,
/// where mutating the scene graph is unsafe. See [`ForeignFrame`].
pub(crate) fn in_foreign_frame() -> bool {
    FOREIGN_FRAMES.get() != 0
}

/// Routes events to handler traits, one at a time.
pub(crate) struct Dispatcher<S> {
    state: *mut S,
    in_dispatch: Cell<bool>,
    deferred: RefCell<VecDeque<Event>>,
    /// How many events the state was given, wrapping around.
    delivered: Cell<usize>,
}

impl<S> Dispatcher<S> {
    pub(crate) fn new(state: *mut S) -> Self {
        Self {
            state,
            in_dispatch: Cell::new(false),
            deferred: RefCell::new(VecDeque::new()),
            delivered: Cell::new(0),
        }
    }

    /// A number that is another one once the state was given an event since.
    pub(crate) fn delivered(&self) -> usize {
        self.delivered.get()
    }

    fn count_delivery(&self) {
        self.delivered.set(self.delivered.get().wrapping_add(1));
    }

    /// Run `f` as a handler frame: events it causes are deferred rather than
    /// delivered, and the loop cannot be driven from inside it.
    ///
    /// `run_inner`'s between-turn `should_stop` needs this. It derefs
    /// [`state_ptr`](Dispatcher::state_ptr) into a `&mut S` and holds it for
    /// the whole call, and it was made with every flag down — `in_dispatch`,
    /// `IN_HANDLER`, `IN_DELIVERY` and `node_borrows` all clear. So a
    /// `should_stop` that called one plain safe mutator on an observed scene
    /// buffer had its event delivered *synchronously*, re-entering the
    /// handlers with a second `&mut S` aliasing the live one — the exact thing
    /// [`emit`](Dispatcher::emit)'s own `# Safety` forbids — and a handler
    /// reached that way saw `node_borrows == 0` and could destroy a node
    /// mid-commit, which wlroots asserts on.
    ///
    /// It is a handler in every way that matters; it was simply never marked
    /// as one, because it is spelled as a query.
    pub(crate) fn in_handler_frame<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = HandlerGuard::enter(&self.in_dispatch);
        f()
    }

    /// The state pointer, for `run_inner`'s between-turn `should_stop` check.
    ///
    /// `pub(crate)` and returning a raw pointer rather than a reference: the
    /// caller has to state, at its own call site, that no handler is running
    /// — which is the only thing that makes a `&mut S` derived from this
    /// sound — and a safe accessor returning `&mut S` would make that
    /// obligation invisible.
    pub(crate) fn state_ptr(&self) -> *mut S {
        self.state
    }

    /// Deliver `ev`, or queue it if a handler is already running.
    ///
    /// `ctx` is whatever `deliver` needs besides the state — for this crate,
    /// the table that turns an [`OutputId`] back into a live object. It is
    /// threaded through rather than captured because `deliver` is a plain `fn`
    /// pointer: the dispatcher stores no closure, so there is nothing for a
    /// closure to borrow from and no lifetime to smuggle past `emit`'s
    /// reentrancy guard.
    ///
    /// # Safety
    ///
    /// The `*mut S` this dispatcher was built with must still be valid and must
    /// not be aliased by any live reference. In particular, `S` must not own
    /// this `Dispatcher` by value (e.g. `struct Compositor { dispatcher:
    /// Dispatcher<Self>, .. }`): this call holds `&self` across
    /// `deliver(&mut *self.state, ..)`, and if the dispatcher lives inside
    /// `S` itself, that `&mut S` reborrows the very `&self` this call is
    /// still holding, which is aliasing UB regardless of the reentrancy
    /// guard. The dispatcher must be reachable from `S` only through a raw
    /// pointer, and any reentrant `emit` call (e.g. from inside `deliver`)
    /// must be made through that raw pointer, not through a reference derived
    /// from `S`.
    ///
    /// `ctx` is borrowed only for the call, so it may overlap this dispatcher —
    /// both borrows are shared.
    pub(crate) unsafe fn emit<C>(&self, ctx: &C, ev: Event, deliver: fn(&C, &mut S, Event)) {
        if self.in_dispatch.get() {
            self.deferred.borrow_mut().push_back(ev);
            return;
        }

        // Sets both flags and clears them on every exit path, unwind included.
        let _handler = HandlerGuard::enter(&self.in_dispatch);

        self.count_delivery();
        // SAFETY: the flag above guarantees no other `&mut S` is live for the
        // duration of this call (any reentrant `emit` sees the flag set and
        // queues instead of calling `deliver`), and the caller guarantees the
        // pointer is valid. `in_dispatch` only excludes a reentrant call on
        // *this* `Dispatcher`; it is a per-dispatcher `Cell` and a second
        // `Dispatcher<S>` built over the same `*mut S` would not consult it.
        // What excludes that case is this call's own `# Safety` clause above
        // (no live aliasing `&mut S`), which `Backend::run`'s `ReentryGuard`
        // discharges by refusing a second concurrent `run`.
        unsafe { deliver(ctx, &mut *self.state, ev) };
        // SAFETY: as above — still inside the guarded region.
        unsafe { self.drain(ctx, deliver) };
    }

    /// Have the handler answer a question that cannot wait, and then deliver what
    /// that caused. `None`, without asking, if a handler is running.
    ///
    /// # Safety
    ///
    /// As for [`emit`](Dispatcher::emit).
    pub(crate) unsafe fn ask<C, R>(
        &self,
        ctx: &C,
        question: impl FnOnce(&mut S) -> R,
        deliver: fn(&C, &mut S, Event),
    ) -> Option<R> {
        if self.in_dispatch.get() {
            return None;
        }
        let _handler = HandlerGuard::enter(&self.in_dispatch);
        self.count_delivery();
        // SAFETY: as in `emit`: no other `&mut S` is live, by the flag above, and
        // the pointer is valid, by the caller.
        let answer = question(unsafe { &mut *self.state });
        // SAFETY: as above, still in the guarded region.
        unsafe { self.drain(ctx, deliver) };
        Some(answer)
    }

    /// Deliver what was queued in an [`in_handler_frame`] that is over, which
    /// no [`emit`] may come after.
    ///
    /// # Safety
    ///
    /// As for [`emit`], and no handler may be running.
    ///
    /// [`in_handler_frame`]: Dispatcher::in_handler_frame
    /// [`emit`]: Dispatcher::emit
    pub(crate) unsafe fn deliver_deferred<C>(&self, ctx: &C, deliver: fn(&C, &mut S, Event)) {
        let _handler = HandlerGuard::enter(&self.in_dispatch);
        // SAFETY: the caller's.
        unsafe { self.drain(ctx, deliver) };
    }

    /// # Safety
    ///
    /// As for [`emit`](Dispatcher::emit), with `in_dispatch` set.
    unsafe fn drain<C>(&self, ctx: &C, deliver: fn(&C, &mut S, Event)) {
        // Drain whatever the handler queued. `pop_front` borrows only for the
        // statement, so a handler may queue more while we deliver.
        loop {
            let next = self.deferred.borrow_mut().pop_front();
            let Some(ev) = next else {
                break;
            };
            self.count_delivery();
            // SAFETY: as above — still inside the guarded region, so no other
            // `&mut S` can be live.
            unsafe { deliver(ctx, &mut *self.state, ev) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// The premise [`IN_HANDLER`] rests on, asserted rather than assumed.
    ///
    /// The guard is thread-scoped: [`crate::EventLoop::dispatch`] refuses while
    /// a handler is on *this* thread's stack. A handler that could move an
    /// `EventLoop` — or a `&Display` it could derive one from — to another
    /// thread would find the flag clear there, dispatch freely, and free an
    /// output this thread still holds a handle to, with no `unsafe` written.
    ///
    /// Today that cannot happen because every one of these types is `!Send`,
    /// which falls out incidentally of holding a `NonNull` or a `PhantomData`
    /// of one. Nothing else states it. A future field — an `Arc`, a plain
    /// `usize` handle — or a well-meant `unsafe impl Send` would void the
    /// entire guard in silence, and no other test would notice.
    mod thread_scoped {
        use static_assertions::assert_not_impl_any;

        assert_not_impl_any!(crate::Display: Send, Sync);
        assert_not_impl_any!(crate::EventLoop<'static>: Send, Sync);
        assert_not_impl_any!(crate::Backend<'static>: Send, Sync);
        assert_not_impl_any!(crate::Output<'static>: Send, Sync);
        // `Region` owns a C allocation and `RegionRef` borrows one, so neither
        // may cross a thread; the raw pointer inside each is what makes that
        // true today, and this is what keeps it true if the representation
        // changes.
        assert_not_impl_any!(crate::Region: Send, Sync);
        assert_not_impl_any!(crate::RegionRef<'static>: Send, Sync);
        // The swapchain manager interior-mutates through `&self` (see
        // `SwapchainManager::apply`), so `Sync` in particular must never
        // arrive silently via a representation change.
        assert_not_impl_any!(crate::SwapchainManager<'static>: Send, Sync);
    }

    /// The other half of the same argument: the plain value types carry no
    /// wlroots ownership at all, so refusing to let them cross a thread would
    /// be a cost with no safety behind it.
    mod thread_free {
        use static_assertions::assert_impl_all;

        assert_impl_all!(crate::Box2D: Send, Sync);
        assert_impl_all!(crate::FBox: Send, Sync);
        assert_impl_all!(crate::Transform: Send, Sync);
        assert_impl_all!(crate::LogLevel: Send, Sync);
    }

    /// Records delivery order, and re-enters the dispatcher from inside a
    /// handler — exactly what wlroots does when a handler destroys an object.
    ///
    /// `reenter_with` is a `Cell`, not a `RefCell`: `Option<Event>` is
    /// `Default`, so `Cell::take` moves the event out and leaves `None` behind
    /// without holding a borrow guard live across the reentrant `emit` call
    /// below — a `RefCell`'s `RefMut` from `borrow_mut().take()` remains live
    /// through the `if let` body in edition 2024 (rescoping only moved it
    /// ahead of the `else` block), so the reentrant call would double-borrow.
    /// `Cell::take` needs no `Copy`; the value is moved.
    struct Recorder {
        seen: Vec<Event>,
        reenter_with: Cell<Option<Event>>,
        dispatcher: *const Dispatcher<Recorder>,
    }

    fn deliver(_ctx: &(), state: &mut Recorder, ev: Event) {
        state.seen.push(ev);
        if let Some(inner) = state.reenter_with.take() {
            // SAFETY: the dispatcher outlives the test body.
            unsafe { (*state.dispatcher).emit(&(), inner, deliver) };
        }
    }

    #[test]
    fn reentrant_events_are_deferred_until_the_outer_handler_returns() {
        let mut state = Recorder {
            seen: Vec::new(),
            reenter_with: Cell::new(Some(Event::OutputDestroyed(OutputId(2)))),
            dispatcher: std::ptr::null(),
        };
        // A raw pointer taken once and used throughout: writing through
        // `state.dispatcher = ..` directly (after already deriving `p`)
        // would invalidate `p` under Stacked/Tree Borrows, which is exactly
        // the aliasing hazard `emit`'s contract forbids. Going through `p`
        // for the write keeps one consistent provenance for the whole test.
        let p = &raw mut state;
        let d = Dispatcher::new(p);
        // SAFETY: `p` is a live, exclusively-derived pointer to `state`, and
        // no reference to `state` exists at this point.
        unsafe { (*p).dispatcher = &raw const d };

        // SAFETY: `state` outlives `d` for the duration of this call, and is
        // reached only through `p`'s provenance from here on.
        unsafe { d.emit(&(), Event::OutputFrame(OutputId(1)), deliver) };

        // `p`'s last use was inside `emit` above, so reading through the
        // original `state` binding here does not conflict with it.
        assert_eq!(
            state.seen,
            vec![
                Event::OutputFrame(OutputId(1)),
                Event::OutputDestroyed(OutputId(2))
            ],
            "the inner event must arrive after the outer handler returns, not during it"
        );
    }

    /// What the answer to a question causes comes after it, and no question comes
    /// while a handler runs.
    #[test]
    fn a_question_is_asked_like_an_event() {
        let caused = Event::OutputDestroyed(OutputId(2));
        let mut state = Recorder {
            seen: Vec::new(),
            reenter_with: Cell::new(None),
            dispatcher: std::ptr::null(),
        };
        // One provenance throughout, as in the tests above.
        let p = &raw mut state;
        let d = Dispatcher::new(p);
        let before = d.delivered();

        // SAFETY: as in the tests above.
        let answer = unsafe {
            d.ask(
                &(),
                |state| {
                    // Another `emit` only defers, and so makes no second borrow.
                    d.emit(&(), caused.clone(), deliver);
                    assert_eq!(state.seen, []);
                    assert_eq!(d.ask(&(), |_| (), deliver), None);
                    7
                },
                deliver,
            )
        };
        assert_eq!(answer, Some(7));
        assert_ne!(d.delivered(), before);
        assert_eq!(state.seen, [caused]);
    }

    /// A scroll deferred behind another handler must arrive with every one
    /// of its eight fields intact. `Event` is queued by value, so the only way
    /// this breaks is a variant that stopped being sound to move — the delta is
    /// carried as `delta_milli` rather than an `f64` for exactly that reason.
    #[test]
    fn a_deferred_pointer_axis_survives_the_queue_unchanged() {
        let scroll = Event::PointerAxis {
            x_milli: 640_500,
            y_milli: 360_250,
            axis: PointerAxis::Horizontal,
            delta_milli: -15_500,
            delta_discrete: -120,
            source: AxisSource::Finger,
            relative_direction: AxisRelativeDirection::Inverted,
            time_msec: 4_242,
        };

        let mut state = Recorder {
            seen: Vec::new(),
            reenter_with: Cell::new(Some(scroll.clone())),
            dispatcher: std::ptr::null(),
        };
        // One provenance throughout, as in the tests above.
        let p = &raw mut state;
        let d = Dispatcher::new(p);
        // SAFETY: as in the tests above.
        unsafe { (*p).dispatcher = &raw const d };

        // SAFETY: as above.
        unsafe { d.emit(&(), Event::OutputFrame(OutputId(1)), deliver) };

        assert_eq!(
            state.seen,
            vec![Event::OutputFrame(OutputId(1)), scroll],
            "the scroll must arrive after the outer handler returns, and              carry the same axis, delta, source and direction it was emitted              with"
        );
    }

    /// A tag deferred behind another handler must arrive with its string
    /// intact — the same queue-survival property the axis test pins, for a
    /// heap payload rather than scalars.
    #[test]
    fn a_deferred_toplevel_tag_survives_the_queue_unchanged() {
        let tag = Event::ToplevelTagChanged(crate::ToplevelId(9), Some("editor".to_string()));

        let mut state = Recorder {
            seen: Vec::new(),
            reenter_with: Cell::new(Some(tag.clone())),
            dispatcher: std::ptr::null(),
        };
        // One provenance throughout, as in the tests above.
        let p = &raw mut state;
        let d = Dispatcher::new(p);
        // SAFETY: as in the tests above.
        unsafe { (*p).dispatcher = &raw const d };

        // SAFETY: as above.
        unsafe { d.emit(&(), Event::OutputFrame(OutputId(1)), deliver) };

        assert_eq!(
            state.seen,
            vec![Event::OutputFrame(OutputId(1)), tag],
            "the tag must arrive after the outer handler returns, carrying the same id and string it was emitted with"
        );
    }

    /// A multi-entry workspace batch deferred behind another handler must
    /// arrive with its order and discriminants intact — including a
    /// [`WorkspaceRequest::Stale`] entry, which is what distinguishes an
    /// all-stale batch from an empty commit.
    #[test]
    fn a_deferred_workspace_commit_survives_the_queue_unchanged() {
        use crate::{StaleRequestKind, WorkspaceGroupId, WorkspaceId};

        let batch = Event::WorkspaceCommit(vec![
            WorkspaceRequest::Activate(WorkspaceId(1)),
            WorkspaceRequest::Stale {
                kind: StaleRequestKind::Remove,
                workspace: None,
                group: Some(WorkspaceGroupId(2)),
            },
            WorkspaceRequest::Remove(WorkspaceId(3)),
        ]);

        let mut state = Recorder {
            seen: Vec::new(),
            reenter_with: Cell::new(Some(batch.clone())),
            dispatcher: std::ptr::null(),
        };
        // One provenance throughout, as in the tests above.
        let p = &raw mut state;
        let d = Dispatcher::new(p);
        // SAFETY: as in the tests above.
        unsafe { (*p).dispatcher = &raw const d };

        // SAFETY: as above.
        unsafe { d.emit(&(), Event::OutputFrame(OutputId(1)), deliver) };

        assert_eq!(
            state.seen,
            vec![Event::OutputFrame(OutputId(1)), batch],
            "the batch must arrive after the outer handler returns, with every entry in order and the stale entry still stale"
        );
    }

    #[test]
    fn non_reentrant_events_dispatch_immediately() {
        let mut state = Recorder {
            seen: Vec::new(),
            reenter_with: Cell::new(None),
            dispatcher: std::ptr::null(),
        };
        let p = &raw mut state;
        let d = Dispatcher::new(p);
        // SAFETY: as in the test above.
        unsafe { (*p).dispatcher = &raw const d };

        // SAFETY: as above.
        unsafe {
            d.emit(&(), Event::NewOutput(OutputId(7)), deliver);
            d.emit(&(), Event::OutputFrame(OutputId(7)), deliver);
        }

        assert_eq!(
            state.seen,
            vec![
                Event::NewOutput(OutputId(7)),
                Event::OutputFrame(OutputId(7))
            ]
        );
        assert!(
            !in_handler(),
            "the handler flag must be clear once dispatch unwinds, or the \
             event loop would stay shut for the rest of this thread's life"
        );
        // One guard sets and clears both flags together, so this also witnesses
        // that the per-dispatcher `in_dispatch` flag was cleared: the only code
        // that can restore `IN_HANDLER` is `HandlerGuard::drop`, which clears
        // `in_dispatch` in the same breath.
    }

    /// A handler-entry/exit marker. Unlike a bare `Event` log, this can tell
    /// deferred delivery apart from naive recursion: both produce the same
    /// final *event* order at one level of reentrancy, but only naive
    /// recursion nests an `Enter` inside another handler's `Enter`/`Exit`
    /// pair.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Trace {
        Enter(Event),
        Exit(Event),
    }

    struct TracingRecorder {
        trace: Vec<Trace>,
        reenter_with: Cell<Option<Event>>,
        dispatcher: *const Dispatcher<TracingRecorder>,
    }

    fn tracing_deliver(_ctx: &(), state: &mut TracingRecorder, ev: Event) {
        state.trace.push(Trace::Enter(ev.clone()));
        if let Some(inner) = state.reenter_with.take() {
            // SAFETY: the dispatcher outlives the test body.
            unsafe { (*state.dispatcher).emit(&(), inner, tracing_deliver) };
        }
        state.trace.push(Trace::Exit(ev));
    }

    /// The load-bearing soundness test: proves the inner handler does not
    /// start running until the outer handler has *fully exited*, not merely
    /// that both events eventually appear in the right order. A dispatcher
    /// that recursed into `deliver` directly (instead of deferring) would
    /// produce `Enter(outer), Enter(inner), Exit(inner), Exit(outer)` here —
    /// a nested pair, still with the events in the same final order as the
    /// correct trace, which is exactly what the plain event-order test above
    /// cannot distinguish.
    #[test]
    fn reentrant_handler_fully_exits_before_the_deferred_handler_enters() {
        let mut state = TracingRecorder {
            trace: Vec::new(),
            reenter_with: Cell::new(Some(Event::OutputDestroyed(OutputId(2)))),
            dispatcher: std::ptr::null(),
        };
        let p = &raw mut state;
        let d = Dispatcher::new(p);
        // SAFETY: as in the tests above.
        unsafe { (*p).dispatcher = &raw const d };

        // SAFETY: `state` outlives `d` for the duration of this call, and is
        // reached only through `p`'s provenance from here on.
        unsafe { d.emit(&(), Event::OutputFrame(OutputId(1)), tracing_deliver) };

        assert_eq!(
            state.trace,
            vec![
                Trace::Enter(Event::OutputFrame(OutputId(1))),
                Trace::Exit(Event::OutputFrame(OutputId(1))),
                Trace::Enter(Event::OutputDestroyed(OutputId(2))),
                Trace::Exit(Event::OutputDestroyed(OutputId(2))),
            ],
            "the inner handler must not start until the outer handler has fully exited"
        );
    }

    /// The thread-scoped half of the guard, which `EventLoop::dispatch`
    /// consults to refuse being driven from inside a handler.
    ///
    /// Asserted from inside the delivery rather than around it, because "set
    /// while a handler runs" is the whole claim; a test that only checked it
    /// was clear afterwards would pass against a flag that is never set.
    #[test]
    fn the_handler_flag_is_set_for_the_duration_of_a_delivery() {
        fn record(_ctx: &(), state: &mut Vec<bool>, _ev: Event) {
            state.push(in_handler());
        }

        let mut seen: Vec<bool> = Vec::new();
        assert!(!in_handler(), "no handler is running before dispatch");

        let p = &raw mut seen;
        let d = Dispatcher::new(p);
        // SAFETY: `seen` outlives `d` and is reached only through `p` from
        // here on; nothing else holds a reference to it across the call.
        unsafe { d.emit(&(), Event::OutputFrame(OutputId(1)), record) };

        assert_eq!(
            seen,
            vec![true],
            "the flag must read set from inside the handler, which is the only \
             place it can do any good"
        );
        assert!(!in_handler(), "and be restored once the delivery returns");
    }
}
