//! Handler traits.
//!
//! Consumers implement these on one state struct, which the dispatcher hands to
//! every handler as `&mut S`. Every method is defaulted, so a consumer
//! implements only what they use.

use crate::{
    ActivationToken, AxisSource, CommittedFields, ConstraintId, CursorShape, CursorShapeDevice,
    DecorationMode, Edges, ForeignToplevelId, GestureId, InputPopupSurfaceId, KeyEvent,
    LayerSurface, LayerSurfaceId, NodeId, Output, OutputId, PointerAxis, Popup, PopupId, PowerMode,
    Region, SceneOutputId, ServerDecorationMode, Surface, SurfaceId, SwitchId, Toplevel,
    ToplevelIcon, ToplevelId, TouchId, Transform, WorkspaceRequest,
};
#[cfg(wlr_has_xwayland)]
use crate::{Box2D, XwaylandSurface, XwaylandSurfaceId};

/// One output head as it stands *after* a client's output-management
/// configuration has been applied and committed.
///
/// Handed to [`OutputHandler::output_configuration_applied`] as an owned value
/// — every field is a copy, and no wlroots pointer is carried across the
/// boundary — so a handler may keep it for as long as it likes. The wlroots
/// `wlr_output_configuration_v1` the values are derived from is freed the
/// instant the apply callback returns; nothing here borrows it.
///
/// The values are what wlroots reports on the output *after* the commit, not
/// what the client requested: `width`/`height`/`refresh_mhz` come from the
/// output's resulting mode (all `0` on a head that ended up disabled),
/// `x`/`y` are the layout position the crate applied (output-management
/// `state_apply` does not place the output — the crate does that separately),
/// and `scale`/`transform`/`enabled` are read back from the committed output.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedHead {
    /// The connector name (`output.name()`), the stable key a compositor
    /// matches a persisted layout against. `None` on the rare output wlroots
    /// has not named yet.
    pub name: Option<String>,
    /// Whether the head is enabled after the commit.
    pub enabled: bool,
    /// Resulting mode width in pixels, `0` if disabled.
    pub width: i32,
    /// Resulting mode height in pixels, `0` if disabled.
    pub height: i32,
    /// Resulting refresh rate in mHz, `0` if disabled or backend-picked.
    pub refresh_mhz: i32,
    /// Layout x position the crate applied.
    pub x: i32,
    /// Layout y position the crate applied.
    pub y: i32,
    /// Resulting scale.
    pub scale: f32,
    /// Resulting transform.
    pub transform: Transform,
}

/// Output lifecycle and frame events.
///
/// # Panics
///
/// Every method here is called from C, underneath an `extern "C"` frame, so a
/// panic escaping one **aborts the process**. That has been defined behaviour
/// rather than undefined since Rust 1.81, but it is still an abort out of a
/// compositor's event loop.
///
/// It is also the intended outcome, so do not read it as a defect to be papered
/// over: unwinding back through wlroots' C frames is not possible, and catching
/// the panic and returning into wlroots would resume a compositor whose state
/// is half-updated and whose invariants the handler just abandoned. Aborting is
/// the honest end.
///
/// The consequence for an implementor is that a handler is not a place for
/// `assert!`, `unwrap`, or indexing that might be out of range. Record the
/// problem in your own state and check it once control is back in your hands.
pub trait OutputHandler {
    /// A new output was attached. The handle is valid only for this call;
    /// remember [`Output::id`] if you need to refer to it later.
    ///
    /// An announcement may be **dropped** rather than delivered. If wlroots
    /// destroys the output between announcing it and this call — which it can,
    /// because an announcement arriving while another handler is running is
    /// queued behind it — there is no longer an object to hand you, and the
    /// event is discarded. See [`destroyed`](OutputHandler::destroyed) for the
    /// consequence.
    fn new_output(&mut self, output: &Output<'_>) {
        let _ = output;
    }

    /// It is a good time to render a frame for this output.
    ///
    /// # Timeliness
    ///
    /// This is delivered like every other event, which means it **may be
    /// deferred**. wlroots emits signals synchronously from inside its own API
    /// calls, so a frame arriving while another handler is already running is
    /// queued and delivered once that handler returns — after wlroots' own
    /// emission has returned, and therefore outside the window wlroots intended
    /// the rendering to happen in.
    ///
    /// That is a genuine cost of this crate's dispatch model and not a bug to
    /// be reported, because the alternative is unsound rather than merely
    /// awkward: delivering directly from inside a running handler would hand
    /// out a second `&mut Self` while the first is still live, which is
    /// undefined behaviour. No rendering deadline is worth that, so the
    /// deferral wins and this is the price.
    ///
    /// A slice that needs the guarantee will have to change the model — a
    /// render-scheduling API that does not put a `&mut Self` on the stack in
    /// the first place, say — rather than special-case this method.
    fn frame(&mut self, output: &Output<'_>) {
        let _ = output;
    }

    /// The output is gone. Only the id is passed, because there is no longer an
    /// object to borrow.
    ///
    /// **`id` may be one you were never told about.** This is delivered
    /// unconditionally *within the `run` that announced the output*, whereas
    /// [`new_output`](OutputHandler::new_output) is dropped when the output
    /// dies before it can be delivered — so an output created and destroyed
    /// while another handler was running produces a `destroyed` with no
    /// preceding `new_output`. That falls out of ids outliving objects on
    /// purpose, and it is not going to change.
    ///
    /// The "within the `run`" qualifier is not decorative: an output
    /// announced by one call to `Backend::run` gets no further events at all
    /// — `destroyed` included — once that call returns. Its registration
    /// lives with that call and is torn down with it, and nothing re-creates
    /// it on a later `run`, so an output that dies after its announcing
    /// `run` has returned never produces a `destroyed` here.
    ///
    /// Write this method so an unknown id is harmless. `remove` on a map that
    /// has no such key is fine; indexing it is not, and a panic here **aborts
    /// the process** rather than failing anything (see the trait's own docs).
    fn destroyed(&mut self, id: OutputId) {
        let _ = id;
    }

    /// The GPU was lost — reset, removed, or otherwise invalidated — and the
    /// renderer [`Runtime::init_graphics`](crate::Runtime::init_graphics)
    /// created can no longer be used.
    ///
    /// Every texture, swapchain and in-flight render pass derived from it is
    /// invalid too. Call
    /// [`Runtime::replace_renderer`](crate::Runtime::replace_renderer) from here,
    /// whose doc has an example: clients stay connected and their windows
    /// mapped. Ignoring it leaves a compositor drawing into a renderer that will
    /// fail every call.
    ///
    /// `rt` is the runtime the run was given, so an implementor does not have
    /// to have kept a clone of it to react. Added in 0.20.19.
    ///
    /// On a renderer a consumer created themselves
    /// ([`Renderer::autocreate`](crate::Renderer::autocreate)) this is not
    /// delivered — ask [`Renderer::is_lost`](crate::Renderer::is_lost) instead.
    ///
    /// **Only [`Backend::run_all`](crate::Backend::run_all) delivers this.**
    /// [`Backend::run`](crate::Backend::run) requires this same trait — so an
    /// implementation written against it compiles, and reads as though it were
    /// wired up — but `run` builds its own empty
    /// [`Runtime`](crate::Runtime) that never has graphics, so there is no
    /// renderer to watch and this is never called. A consumer using `run` and
    /// treating this as their GPU-reset recovery path has no recovery path at
    /// all: on a reset the compositor keeps drawing into a renderer that fails
    /// every call, with no notification and no error. Use `run_all` if you need
    /// it, or poll [`Renderer::is_lost`](crate::Renderer::is_lost) on a
    /// renderer you own.
    ///
    /// Since 0.20.42 this is delivered for a renderer that was made during the
    /// run too, be it by [`Runtime::init_graphics`](crate::Runtime::init_graphics)
    /// from a handler or by a switch. Before, nobody was listening to those.
    fn renderer_lost(&mut self, rt: &crate::Runtime) {
        let _ = rt;
    }

    /// The renderer that
    /// [`Runtime::replace_renderer`](crate::Runtime::replace_renderer) made is in
    /// use now, and the old one is gone. `kind` is what it returned.
    ///
    /// The place to set anew what the old renderer took along: the image of an
    /// [`OutputCursor`](crate::OutputCursor), and after a loss the buffers given
    /// to [`Runtime::set_scene_buffer`](crate::Runtime::set_scene_buffer). Every
    /// output gets a [`frame`](OutputHandler::frame) by itself.
    ///
    /// Do not call `replace_renderer` from here unconditionally: that would go on
    /// forever. Added in 0.20.42.
    fn renderer_replaced(&mut self, rt: &crate::Runtime, kind: crate::RendererKind) {
        let _ = (rt, kind);
    }

    /// An observed scene buffer node is now displayed on `scene_output`.
    ///
    /// Delivered only for nodes a consumer asked about with
    /// [`Runtime::observe_scene_buffer`](crate::Runtime::observe_scene_buffer):
    /// these signals fire per buffer node, and linking a listener into every
    /// node in a scene to deliver events nobody wanted would be a cost with no
    /// buyer. Added in 0.20.19.
    ///
    /// This is the signal a compositor uses to follow a window between
    /// monitors — it fires for a client's surface node as readily as for one
    /// this crate created.
    fn scene_buffer_output_enter(
        &mut self,
        rt: &crate::Runtime,
        node: NodeId,
        scene_output: SceneOutputId,
    ) {
        let _ = (rt, node, scene_output);
    }

    /// An observed scene buffer node is no longer displayed on `scene_output`.
    /// The mirror of
    /// [`scene_buffer_output_enter`](OutputHandler::scene_buffer_output_enter),
    /// with the same opt-in. Added in 0.20.19.
    fn scene_buffer_output_leave(
        &mut self,
        rt: &crate::Runtime,
        node: NodeId,
        scene_output: SceneOutputId,
    ) {
        let _ = (rt, node, scene_output);
    }

    /// The set of scene outputs an observed node is displayed on changed.
    ///
    /// The set itself is **not** carried: ask
    /// [`Runtime::scene_buffer_active_outputs`](crate::Runtime::scene_buffer_active_outputs)
    /// for it. wlroots hands this signal an array valid only for its own
    /// emission, and this crate's events carry ids and scalars so that a
    /// deferred one cannot name freed memory; the array is snapshotted when the
    /// signal fires and read back here. Added in 0.20.19.
    fn scene_buffer_outputs_update(&mut self, rt: &crate::Runtime, node: NodeId) {
        let _ = (rt, node);
    }

    /// An observed scene buffer node was sampled while `scene_output` was
    /// rendered.
    ///
    /// `direct_scanout` is true when wlroots handed the buffer straight to the
    /// display controller instead of compositing it — which is what a
    /// compositor tuning for full-screen video wants to know. Added in 0.20.19.
    fn scene_buffer_output_sample(
        &mut self,
        rt: &crate::Runtime,
        node: NodeId,
        scene_output: SceneOutputId,
        direct_scanout: bool,
    ) {
        let _ = (rt, node, scene_output, direct_scanout);
    }

    /// An observed scene buffer node may draw its next frame.
    ///
    /// `when` is the timestamp wlroots named, read when the signal fired rather
    /// than when this was delivered. For a client's surface the scene answers
    /// this itself; this is the notification for a buffer node whose pixels the
    /// compositor produces. Added in 0.20.19.
    fn scene_buffer_frame_done(
        &mut self,
        rt: &crate::Runtime,
        node: NodeId,
        scene_output: SceneOutputId,
        when: std::time::Duration,
    ) {
        let _ = (rt, node, scene_output, when);
    }

    /// A client's `zwlr_output_manager_v1` configuration was applied and
    /// committed. `heads` is the resulting per-head state as owned
    /// [`AppliedHead`] values (see that type's own doc) — the compositor's cue
    /// to re-derive its geometry from the new layout and persist it.
    ///
    /// Added additively — see the guarantee in [`crate`].
    ///
    /// Only fired after a **successful** apply — a rejected configuration
    /// sends the client `failed` and this is not called. The crate has already
    /// committed each head and applied its layout position by the time this
    /// runs; the handler's job is its own bookkeeping, exactly as
    /// `session_lock_changed`'s is.
    ///
    /// **The crate deliberately does not re-broadcast the new layout to the
    /// other bound `zwlr_output_manager_v1` clients from here** — that would
    /// force a serial bump before the compositor has settled (and persisted)
    /// its geometry. Your implementation MUST call
    /// [`Runtime::update_output_manager_state`](crate::Runtime::update_output_manager_state)
    /// once it has re-derived and persisted the layout, so every other bound
    /// manager sees the fresh head state and a bumped serial. Skipping it
    /// leaves those clients with a stale view until the next output change.
    fn output_configuration_applied(&mut self, heads: Vec<AppliedHead>) {
        let _ = heads;
    }

    /// A `gamma-control-v1` client set (or wlroots otherwise changed) this
    /// output's gamma ramp.
    ///
    /// Notification only, and defaulted to a no-op. Unlike
    /// [`SeatHandler::request_set_shape`](crate::SeatHandler::request_set_shape)
    /// or [`SeatHandler::request_activate`](crate::SeatHandler::request_activate),
    /// there is nothing to *apply* here: [`Runtime::create_gamma_control_manager`](crate::Runtime::create_gamma_control_manager)
    /// wires the manager straight into this runtime's scene
    /// (`wlr_scene_set_gamma_control_manager_v1`), which is wlroots' own
    /// recommended integration — the scene renderer applies the ramp (or
    /// signals `failed`) itself, on its own commit path, before this handler
    /// ever runs. This exists purely for a compositor that wants to react —
    /// log the change, or keep its own idea of the output's gamma state in
    /// step.
    fn gamma_control_changed(&mut self, output: OutputId) {
        let _ = output;
    }

    /// An output state was committed. `fields` names what changed, `when` is
    /// the commit timestamp wlroots recorded.
    ///
    /// This fires for every commit — including ones this compositor did not
    /// make (backend-driven mode repair, for instance). It is observation,
    /// not a veto point: the state is already applied.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn output_committed(
        &mut self,
        output: &Output<'_>,
        fields: CommittedFields,
        when: std::time::Duration,
    ) {
        let _ = (output, fields, when);
    }

    /// An output was damaged. `damage` is the buffer-local region to repaint.
    ///
    /// Damages that queue behind a running handler are unioned and delivered
    /// once carrying the accumulated set — not once per emission — and if no
    /// snapshot survived to delivery this is not called at all. There is no
    /// empty-damage call and no per-emission 1:1 delivery to rely on.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn output_damaged(&mut self, output: &Output<'_>, damage: Region) {
        let _ = (output, damage);
    }

    /// An output state is about to commit, before backends have validated it.
    /// Same payload as [`output_committed`](OutputHandler::output_committed);
    /// the state is staged, not yet applied.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn output_precommitted(
        &mut self,
        output: &Output<'_>,
        fields: CommittedFields,
        when: std::time::Duration,
    ) {
        let _ = (output, fields, when);
    }

    /// A client bound the output global. Rarely actionable — recorded so a
    /// compositor can notice unexpected clients, not so it can refuse them
    /// (the bind already happened).
    ///
    /// Added additively — see the guarantee in [`crate`].
    ///
    /// Fires only with a Wayland client in the loop; the in-tree harness
    /// has none, so this is e2e-only (icedtea harness — no wlr milestone,
    /// the gap is environmental, not API).
    fn output_bound(&mut self, output: &Output<'_>) {
        let _ = output;
    }

    /// A client requested an output state change (output-management
    /// protocol). `fields` names what was asked for, not what was applied:
    /// applying it is the compositor's decision, made by committing its own
    /// state for this output.
    ///
    /// Added additively — see the guarantee in [`crate`].
    ///
    /// Fires only with a client speaking output-management; e2e-only
    /// (icedtea harness — no wlr milestone, the gap is environmental).
    fn output_state_requested(&mut self, output: &Output<'_>, fields: CommittedFields) {
        let _ = (output, fields);
    }

    /// A client requested an output power mode. `mode` names what was asked
    /// for, not what was applied: acting on it — disabling the output for
    /// [`PowerMode::Off`](crate::PowerMode::Off), re-enabling for
    /// [`PowerMode::On`](crate::PowerMode::On) — is the compositor's call,
    /// made by committing its own state for the output it tracks under this
    /// id. It takes an [`OutputId`] rather than an `&Output` by convention:
    /// manager-scoped signals (power, gamma) pass ids while output-scoped
    /// signals pass handles.
    ///
    /// Added additively — see the guarantee in [`crate`].
    ///
    /// Fires only when a client bound to `zwlr_output_power_manager_v1`
    /// requests a mode; requires
    /// [`Runtime::create_power_manager`](crate::Runtime::create_power_manager).
    fn output_power_mode_requested(&mut self, output: OutputId, mode: PowerMode) {
        let _ = (output, mode);
    }
}

/// File-descriptor source readiness.
///
/// # Panics
///
/// As for [`OutputHandler`]: this runs underneath an `extern "C"` frame, so a
/// panic escaping it aborts the process.
pub trait FdHandler {
    /// `source` is ready.
    ///
    /// `fd` is the descriptor that was registered, borrowed for this call
    /// only — the [`Runtime`](crate::Runtime) owns it and closes it when it
    /// drops, so nothing here may close it or take ownership of it (do not
    /// build a `File` from it; use a borrowing reader).
    ///
    /// Draining the fd is the implementor's job. libwayland's event loop is
    /// level-triggered, so an implementor that reads nothing is called again
    /// on the next turn, forever.
    fn fd_ready(
        &mut self,
        source: crate::SourceId,
        fd: std::os::fd::BorrowedFd<'_>,
        readiness: crate::Readiness,
    ) {
        let _ = (source, fd, readiness);
    }
}

/// Control over how long [`Backend::run_all`](crate::Backend::run_all) keeps
/// dispatching.
///
/// Unlike every other trait here, this one is **not** called from C: `run_all`
/// calls it between dispatch turns, with no handler on the stack. A panic here
/// unwinds normally out of `run_all`. It is still the wrong place for one.
pub trait LoopHandler {
    /// Called once per dispatch turn, after that turn's events, if there were
    /// any, have been delivered. Return `true` to end the run.
    ///
    /// **It can be asked without a new event.** The first turn of a run does not
    /// wait, and neither does one that follows a call of any handler since this
    /// was last asked: that may have changed the answer. So one that always
    /// returns `true` ends the run at once, and does not wait for an event. To
    /// run until something happens, have the handler for it set a flag, and
    /// return that.
    ///
    /// **Do not cause an event each time**, or the loop never sleeps and keeps
    /// the CPU busy. For example,
    /// [`Runtime::schedule_frame`](crate::Runtime::schedule_frame) in here on
    /// every turn does so while
    /// [`OutputHandler::frame`](crate::OutputHandler::frame) commits nothing to
    /// that output, or fails to. Do it only when there is something new to draw.
    ///
    /// Consulted under both [`Until::Turns`](crate::Until::Turns) and
    /// [`Until::Stop`](crate::Until::Stop) — but *between* turns, never
    /// during one. Under [`Until::Stop`](crate::Until::Stop) any other turn than
    /// those above only happens when the loop has something to dispatch, so a
    /// run whose events dry up blocks in `poll` and does not ask again: this
    /// bounds a run that keeps receiving events, and cannot rescue one that
    /// stops. If you need a run that ends whatever the event traffic does, use
    /// [`Until::Turns`](crate::Until::Turns), whose count is enforced by
    /// `run_all` itself.
    ///
    /// The same goes for a condition another thread makes true: it does not
    /// wake the loop, so the thread must do that itself, *after* changing the
    /// state this reads. In particular, a Wayland client thread disconnecting
    /// is a wakeup, but it comes before
    /// [`JoinHandle::is_finished`](std::thread::JoinHandle::is_finished) turns
    /// true, so stopping on that alone can block forever. Set a flag and then
    /// write to a pipe registered with [`Runtime::add_fd`](crate::Runtime::add_fd).
    ///
    /// The events that something done in here causes are delivered after it
    /// returns, also when it returns `true`: handlers can still be called
    /// before the run ends.
    fn should_stop(&mut self) -> bool {
        false
    }
}

/// xdg-shell toplevel lifecycle.
///
/// Declared with no methods in 0.20.1 so that [`Handlers`]' supertrait list
/// could freeze from the first release; these methods were added in 0.20.2 —
/// see the guarantee in [`crate`].
///
/// `request_maximize`, `request_fullscreen`, `request_move` and
/// `request_resize` were added in 0.20.7, on the same terms.
///
/// `new_layer_surface`, `layer_surface_commit`, `layer_surface_mapped`,
/// `layer_surface_unmapped` and `layer_surface_destroyed` were added in
/// 0.20.11, on the same terms — wlr-layer-shell surfaces are not
/// xdg-shell toplevels, but they share this trait rather than getting their
/// own for the identical reason `request_decoration_mode` does: one more
/// defaulted method costs an implementor nothing, and a second trait would
/// cost every consumer a second (also-empty) `impl` block.
///
/// `surface_committed`, `surface_mapped`, `surface_unmapped`,
/// `surface_destroyed` and `new_subsurface` — the generic `wlr_surface`
/// lifecycle, alongside the role-specific methods above — were added in
/// 0.20.36, on the same terms. They live
/// here rather than on a new `SurfaceHandler` for the reason this trait's own
/// doc gives, and because adding a trait to [`Handlers`]' supertrait list
/// would be a source-breaking change to a frozen bound.
///
/// # Panics
///
/// As for [`OutputHandler`]: every method runs underneath an `extern "C"`
/// frame, so a panic escaping one aborts the process.
pub trait ToplevelHandler {
    /// A client created a toplevel. It is **not** mapped yet and has no
    /// buffer: nothing about its size or content is known, and the client is
    /// waiting for a configure.
    ///
    /// Record [`Toplevel::id`] here; the handle is valid only for this call.
    /// It is too early to configure the client:
    /// [`Runtime::set_toplevel_size`](crate::Runtime::set_toplevel_size) and
    /// the setters of its bounds, of its activated, maximized, fullscreen,
    /// resizing, tiled, constrained and suspended states and of its window
    /// manager capabilities return `None` until
    /// [`initial_commit`](ToplevelHandler::initial_commit). What only this
    /// compositor sees can be set already: its position, whether it is
    /// visible, and its parent.
    fn new_toplevel(&mut self, toplevel: &Toplevel<'_>) {
        let _ = toplevel;
    }

    /// The client committed for the first time, which is where xdg-shell
    /// requires the compositor to answer with a configure.
    ///
    /// Stage whatever you want in that configure —
    /// [`Runtime::set_toplevel_size`](crate::Runtime::set_toplevel_size) and
    /// its siblings — and this crate schedules it right after this event is
    /// delivered. "Schedules", not "sends": the configure goes out from an
    /// idle source, not synchronously from inside this call, and — under
    /// deferral, if this event was queued behind a handler already running —
    /// the schedule can be requested before this method actually runs,
    /// rather than strictly after it returns. Either way the client ends up
    /// configured, which is the guarantee that matters: if you stage nothing,
    /// it is configured with its own preferred size, because a client that is
    /// never configured never maps and the symptom is an invisible window
    /// rather than an error. What is not guaranteed under deferral is that
    /// the *first* configure a client sees necessarily carries whatever this
    /// method goes on to stage.
    fn initial_commit(&mut self, toplevel: &Toplevel<'_>) {
        let _ = toplevel;
    }

    /// The toplevel has a buffer and should be displayed.
    ///
    /// The crate has already inserted it into the scene graph by this point,
    /// so positioning it here takes effect on the first frame it appears in.
    fn mapped(&mut self, toplevel: &Toplevel<'_>) {
        let _ = toplevel;
    }

    /// The toplevel should not be displayed any more — a null buffer, or the
    /// role object going away. Only the id, because the handle may already be
    /// unusable.
    ///
    /// **Not** the same as destruction: a toplevel can be unmapped and mapped
    /// again, keeping its id.
    fn unmapped(&mut self, id: ToplevelId) {
        let _ = id;
    }

    /// The client sent `set_title`.
    fn title_changed(&mut self, toplevel: &Toplevel<'_>) {
        let _ = toplevel;
    }

    /// The toplevel is gone. Only the id is passed, because there is no
    /// longer an object to borrow.
    ///
    /// **`id` may be one you were never told about**, for the same reason
    /// [`OutputHandler::destroyed`] documents: an announcement that arrived
    /// while another handler was running is queued, and a toplevel created
    /// and destroyed inside that window produces a destroy with no preceding
    /// `new_toplevel`. Write this so an unknown id is harmless — `remove` on
    /// a map, never indexing.
    fn toplevel_destroyed(&mut self, id: ToplevelId) {
        let _ = id;
    }

    /// The client asked to (un)maximize (`xdg_toplevel.set_maximized` /
    /// `unset_maximized`). `maximize` is the state the client asked for —
    /// the requested *target*, not a toggle: `true` for `set_maximized`,
    /// `false` for `unset_maximized`, regardless of the current state.
    ///
    /// The whole handle is passed, not just the id, because deciding whether
    /// to grant a state request is policy, and policy usually wants
    /// [`Toplevel::title`](crate::Toplevel::title) /
    /// [`app_id`](crate::Toplevel::app_id) — unlike
    /// [`request_move`](ToplevelHandler::request_move) /
    /// [`request_resize`](ToplevelHandler::request_resize), which get a bare
    /// id because the handle offers nothing move-specific.
    ///
    /// xdg-shell requires the compositor to answer *every* such request
    /// with a configure, whether or not it grants it — ignoring the request
    /// is legal, ignoring the configure is not. This default does nothing,
    /// and it is still protocol-correct: the guarantee lives in the
    /// **dispatch layer**, not here. After this method returns, dispatch
    /// unconditionally schedules a bare configure on this toplevel
    /// ([`Runtime::configure_toplevel`](crate::Runtime::configure_toplevel))
    /// — a default trait method has no `Runtime` to send one with itself.
    /// wlroots coalesces a second scheduled configure into whatever this
    /// call already staged (`Runtime::set_toplevel_*`), so overriding this
    /// method to honour the request costs nothing extra: the dispatch
    /// layer's schedule after it returns is harmless, not a duplicate send.
    ///
    /// A client may ask before its first commit, when nothing can be
    /// configured yet and `Runtime::set_toplevel_*` returns `None`. Grant
    /// such a request from
    /// [`initial_commit`](ToplevelHandler::initial_commit), where
    /// [`Toplevel::requested`](crate::Toplevel::requested) still has it.
    fn request_maximize(&mut self, toplevel: &Toplevel<'_>, maximize: bool) {
        let _ = (toplevel, maximize);
    }

    /// The client asked to (un)fullscreen (`xdg_toplevel.set_fullscreen` /
    /// `unset_fullscreen`). `fullscreen` is the state the client asked for,
    /// on the same terms as `maximize` above: a target, not a toggle.
    ///
    /// Same contract as
    /// [`request_maximize`](ToplevelHandler::request_maximize) throughout —
    /// the dispatch layer, not this default, guarantees the answering
    /// configure, and the handle is passed for the same policy reason.
    ///
    /// Asking before the first commit is the usual way for a client to start
    /// fullscreen. Nothing can be configured then, and
    /// [`Runtime::set_toplevel_fullscreen`](crate::Runtime::set_toplevel_fullscreen)
    /// returns `None`, so grant it from
    /// [`initial_commit`](ToplevelHandler::initial_commit), where
    /// [`Toplevel::requested`](crate::Toplevel::requested) still has it.
    fn request_fullscreen(&mut self, toplevel: &Toplevel<'_>, fullscreen: bool) {
        let _ = (toplevel, fullscreen);
    }

    /// The client asked to be minimized (`xdg_toplevel.set_minimized`). Its
    /// title bar has a button for that only if it is told that the compositor
    /// can do it, see
    /// [`Runtime::set_toplevel_wm_capabilities`](crate::Runtime::set_toplevel_wm_capabilities).
    ///
    /// xdg-shell has neither an answer to this nor a request for the opposite,
    /// and a client is not told that it is minimized. So ignoring it is legal,
    /// and nothing is sent after this returns.
    ///
    /// A client may ask before its first commit. The window is not mapped then,
    /// and [`Toplevel::requested`](crate::Toplevel::requested) still has the
    /// request later: it stays `minimized` until the toplevel is unmapped.
    ///
    /// Added in 0.20.44.
    fn request_minimize(&mut self, id: ToplevelId) {
        let _ = id;
    }

    /// Interactive move request (`xdg_toplevel.move`).
    ///
    /// Unlike maximizing and fullscreen above, ignoring this is legal on its own
    /// terms — an interactive move that never starts is not a protocol
    /// violation — so there is no configure guarantee to keep and no
    /// dispatch-layer follow-up after it.
    ///
    /// Only the id, not a [`Toplevel`] handle: starting an interactive move
    /// needs the pointer's position and the compositor's own window
    /// geometry, none of which the handle carries, so borrowing it would buy
    /// nothing.
    ///
    /// The seat and serial the wire event carries are deliberately not
    /// passed through: this crate does not forward them, so a compositor
    /// wanting interactive move/resize enforces its own pointer-pressed
    /// policy rather than trusting the client's claim of an active grab.
    fn request_move(&mut self, id: ToplevelId) {
        let _ = id;
    }

    /// Interactive resize request (`xdg_toplevel.resize`). `edges` is which
    /// edge(s) the client reported dragging. Same no-guarantee contract as
    /// [`request_move`](ToplevelHandler::request_move), and the same reason
    /// seat/serial are absent.
    fn request_resize(&mut self, id: ToplevelId, edges: Edges) {
        let _ = (id, edges);
    }

    /// The client asked for its window menu to be shown at a surface-local
    /// point (`xdg_toplevel.show_window_menu`).
    ///
    /// `x`/`y` are in the toplevel surface's own coordinates. Only the id, not
    /// a [`Toplevel`] handle, for the same reason
    /// [`request_move`](ToplevelHandler::request_move) passes one: showing a
    /// menu needs the compositor's own placement policy and current input
    /// state, none of which the handle carries, and the seat/serial the wire
    /// event also carried are deliberately dropped.
    ///
    /// Added in 0.20.36 — see the guarantee in [`crate`].
    fn request_show_window_menu(&mut self, id: ToplevelId, x: i32, y: i32) {
        let _ = (id, x, y);
    }

    /// The client (un)stated a decoration-mode preference for this toplevel,
    /// via `zxdg_decoration_manager_v1`/`zxdg_toplevel_decoration_v1`.
    ///
    /// `preference` is what the client asked for:
    /// `Some(`[`DecorationMode::ClientSide`]`)` or
    /// `Some(`[`DecorationMode::ServerSide`]`)`, or `None` if it stated no
    /// preference at all (`requested_mode` reads
    /// `WLR_XDG_TOPLEVEL_DECORATION_V1_MODE_NONE`) — a client that has not
    /// called `set_mode`, which the protocol allows and which is also how
    /// this fires for a decoration whose client never asks at all.
    ///
    /// Answer with
    /// [`Runtime::set_decoration_mode`](crate::Runtime::set_decoration_mode)
    /// from inside this call. It takes the same [`DecorationMode`], so
    /// honoring the client is `set_decoration_mode(id, pref)` for whatever
    /// `pref` arrived — a preference is only a request, though, and
    /// answering with the other variant is equally valid.
    ///
    /// wlroots requires a mode be set before the toplevel's initial commit
    /// is answered, so — same coalescing pattern as
    /// [`request_maximize`](ToplevelHandler::request_maximize)'s bare
    /// configure — the dispatch layer sends
    /// [`DecorationMode::ServerSide`] after this method returns, but *only*
    /// if this method sent nothing itself: unlike the configure case,
    /// sending twice here is not harmless (it would tell the client
    /// server-side and then, in the same turn, whatever this method asked
    /// for), so the default is conditional rather than unconditional.
    fn request_decoration_mode(&mut self, id: ToplevelId, preference: Option<DecorationMode>) {
        let _ = (id, preference);
    }

    /// The client made the object by which it speaks of its title bar
    /// (`zxdg_toplevel_decoration_v1`). It has not said yet what it wants, and
    /// may never.
    ///
    /// By the protocol a client without the object draws its own title bar, and
    /// one that has it and states no preference leaves the choice to the
    /// compositor. This tells the two apart before
    /// [`initial_commit`](ToplevelHandler::initial_commit), where the size is
    /// chosen. [`request_decoration_mode`](ToplevelHandler::request_decoration_mode)
    /// is called for a client that states nothing as well, but only after that,
    /// and not if [`Runtime::set_decoration_mode`](crate::Runtime::set_decoration_mode)
    /// was called for it by then, which works from here on.
    ///
    /// Added in 0.20.44.
    fn decoration_created(&mut self, id: ToplevelId) {
        let _ = id;
    }

    /// The client destroyed that object, and draws its own title bar from now
    /// on, if any. It is told of no mode any more, and `Runtime::set_decoration_mode`
    /// returns `None`.
    ///
    /// Not called if the toplevel goes first, which
    /// [`toplevel_destroyed`](ToplevelHandler::toplevel_destroyed) tells of. As
    /// a client disconnects, its objects go in any order, so this may come right
    /// before that.
    ///
    /// Added in 0.20.44.
    fn decoration_destroyed(&mut self, id: ToplevelId) {
        let _ = id;
    }

    /// Who draws the title bar of this toplevel by the KDE protocol, which GTK
    /// speaks, has changed. See
    /// [`Runtime::create_server_decoration_manager`](crate::Runtime::create_server_decoration_manager).
    ///
    /// `mode` is what is in force and what the client was told, not a request:
    /// here the client decides, and there is no way to answer with another
    /// mode. It is called with
    ///
    /// - the default mode, as the client makes its object. If it did that before
    ///   there was a toplevel, this is called right after
    ///   [`new_toplevel`](ToplevelHandler::new_toplevel).
    /// - the mode that the client asks for, if that is another than before.
    /// - `None`, as the client destroys the object. Not if the toplevel goes
    ///   first; as a client disconnects, this may come right before that.
    ///
    /// A client that says nothing by either protocol draws its own title bar, if
    /// any. **One that uses both** is told of here and in
    /// [`request_decoration_mode`](ToplevelHandler::request_decoration_mode),
    /// each by itself. Go by xdg-decoration then, as long as its object is there:
    /// it is the newer one, and the only one where the client has to do as the
    /// compositor says. [`Runtime::server_decoration_mode`](crate::Runtime::server_decoration_mode)
    /// says what holds by this one once that object is gone.
    ///
    /// Added in 0.20.44.
    fn server_decoration_changed(&mut self, id: ToplevelId, mode: Option<ServerDecorationMode>) {
        let _ = (id, mode);
    }

    /// A client created a wlr-layer-shell surface (`get_layer_surface`).
    ///
    /// Added in 0.20.11 — see the guarantee in [`crate`], and this trait's own
    /// doc for why `request_maximize` and its 0.20.7 siblings live here rather
    /// than on a `LayerShellHandler`.
    ///
    /// Like [`new_toplevel`](ToplevelHandler::new_toplevel), the surface is
    /// not mapped yet and has no buffer. Answer with
    /// [`Runtime::configure_layer_surface`](crate::Runtime::configure_layer_surface)
    /// from here (or later, from
    /// [`layer_surface_commit`](ToplevelHandler::layer_surface_commit)) —
    /// see that method's own doc for what happens if nothing ever answers.
    /// Record [`LayerSurface::id`] if you need to refer to this surface
    /// later; the handle is valid only for this call.
    fn new_layer_surface(&mut self, surface: &LayerSurface<'_>) {
        let _ = surface;
    }

    /// The client committed to this layer surface's underlying `wl_surface`.
    ///
    /// Unlike [`initial_commit`](ToplevelHandler::initial_commit), this
    /// fires on **every** commit, not only the first — wlr-layer-shell
    /// clients routinely re-anchor, resize their exclusive zone, or change
    /// margins after mapping, each by way of another `wl_surface.commit`,
    /// and a compositor generally wants to see all of them, not just the
    /// one that maps the surface. Use
    /// [`LayerSurface::layer`]/[`anchor`](LayerSurface::anchor)/etc. to read
    /// whatever changed.
    fn layer_surface_commit(&mut self, surface: &LayerSurface<'_>) {
        let _ = surface;
    }

    /// The layer surface has a buffer and should be displayed. Only the id,
    /// mirroring [`mapped`](ToplevelHandler::mapped)'s toplevel counterpart
    /// — the crate has already inserted this surface into the scene graph
    /// by this point.
    fn layer_surface_mapped(&mut self, id: LayerSurfaceId) {
        let _ = id;
    }

    /// The layer surface should not be displayed any more. Not the same as
    /// destruction — mirrors
    /// [`unmapped`](ToplevelHandler::unmapped)'s toplevel counterpart
    /// exactly, including that a layer surface can unmap and remap while
    /// keeping its id.
    fn layer_surface_unmapped(&mut self, id: LayerSurfaceId) {
        let _ = id;
    }

    /// The layer surface is gone. Only the id, for the identical reason
    /// [`toplevel_destroyed`](ToplevelHandler::toplevel_destroyed) documents
    /// — including that **`id` may be one you were never told about**, on
    /// the same "queued behind a running handler" grounds. Write this so an
    /// unknown id is harmless.
    fn layer_surface_destroyed(&mut self, id: LayerSurfaceId) {
        let _ = id;
    }

    /// A tracked `wlr_surface` committed, on **every** commit — the generic
    /// counterpart of [`layer_surface_commit`](ToplevelHandler::layer_surface_commit),
    /// which fires for the same reason and is not limited to the first commit.
    ///
    /// Added additively — see the guarantee in [`crate`].
    ///
    /// Fires for every surface this run tracks — a toplevel, a layer surface,
    /// a popup, an Xwayland content surface, a session-lock surface, and every
    /// plain sub-surface beneath them. A `Surface` is handed over rather than
    /// a bare id because a commit is exactly when the new size is worth
    /// reading ([`Surface::current_size`]); unlike
    /// [`surface_mapped`](ToplevelHandler::surface_mapped), the handle still
    /// names a live object here.
    fn surface_committed(&mut self, surface: &Surface<'_>) {
        let _ = surface;
    }

    /// A tracked `wlr_surface` has a buffer and should be displayed.
    ///
    /// Only the id, mirroring
    /// [`layer_surface_mapped`](ToplevelHandler::layer_surface_mapped) — the
    /// crate has already inserted the surface (or its role object) into the
    /// scene graph by this point, and the id is what a handler remembers.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn surface_mapped(&mut self, id: SurfaceId) {
        let _ = id;
    }

    /// A tracked `wlr_surface` should not be displayed any more. Not the same
    /// as destruction — a surface can unmap and map again while keeping its
    /// id. Mirrors [`layer_surface_unmapped`](ToplevelHandler::layer_surface_unmapped).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn surface_unmapped(&mut self, id: SurfaceId) {
        let _ = id;
    }

    /// A tracked `wlr_surface` is gone. Only the id, for the identical reason
    /// [`toplevel_destroyed`](ToplevelHandler::toplevel_destroyed) documents —
    /// including that **`id` may be one you were never told about**, on the
    /// same "queued behind a running handler" grounds. Write this so an
    /// unknown id is harmless.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn surface_destroyed(&mut self, id: SurfaceId) {
        let _ = id;
    }

    /// A new child sub-surface was added to `parent`'s committed state.
    ///
    /// `parent` is the surface the child was added to; `child` is the child's
    /// own generic id, which is also its [`Surface::id`] once a handler is
    /// given it. wlroots reports this once per child, from the parent's
    /// `new_subsurface` signal, at the moment the child joins the parent's
    /// current state — not when the role object is created.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn new_subsurface(&mut self, parent: SurfaceId, child: SurfaceId) {
        let _ = (parent, child);
    }

    /// A client created an `xdg_popup` — a menu, tooltip, dropdown or popover —
    /// on one of your toplevels, on one of your layer surfaces, or on another
    /// popup.
    ///
    /// [`Popup::parent`](crate::Popup::parent) tells you which, and it is the
    /// **only** way to find out: a layer-shell popup is created with a NULL xdg
    /// parent and reparented by `zwlr_layer_surface_v1.get_popup` afterwards, so
    /// the popup's own `parent` field is null at exactly the moment the question
    /// is asked. This crate records the answer at announcement time.
    ///
    /// The popup is **not** mapped yet and has no buffer. The crate has already
    /// inserted it into the scene graph, as a subtree of its parent's, so it
    /// stacks with its parent and hit-tests correctly without anything further.
    ///
    /// Place it here — compute a constraint box in the **root toplevel parent
    /// surface's** coordinate system and call
    /// [`Runtime::configure_popup`](crate::Runtime::configure_popup). If you do
    /// nothing, the dispatch layer still answers the popup's initial commit
    /// (xdg-shell requires an answer or the popup never maps), and the client
    /// gets the geometry its own positioner asked for, unconstrained.
    ///
    /// Record [`Popup::id`](crate::Popup::id); the handle is valid only for
    /// this call.
    fn new_popup(&mut self, popup: &Popup<'_>) {
        let _ = popup;
    }

    /// The popup committed for the first time, which is where xdg-shell
    /// requires the compositor to answer with a configure.
    ///
    /// The crate schedules that configure unconditionally right after this
    /// method returns, so a handler that does nothing still produces a popup
    /// that maps. Re-place it here if the placement depends on something only
    /// the first commit revealed.
    fn popup_initial_commit(&mut self, popup: &Popup<'_>) {
        let _ = popup;
    }

    /// The popup has a buffer and should be displayed.
    fn popup_mapped(&mut self, id: PopupId) {
        let _ = id;
    }

    /// The popup should not be displayed any more — a null buffer, or the role
    /// object going away.
    ///
    /// **Not** the same as destruction: a popup can be unmapped and mapped
    /// again, keeping its id.
    ///
    /// If it had a grab, that is still in force here and ends right after, so
    /// the `focus_*` methods cannot move the keyboard yet. They can from
    /// [`popup_destroyed`](ToplevelHandler::popup_destroyed), which a client
    /// that only hides its popup leaves out; a compositor should then move it
    /// at the next key or button, before that is delivered.
    fn popup_unmapped(&mut self, id: PopupId) {
        let _ = id;
    }

    /// The client sent `xdg_popup.reposition` with a new positioner.
    ///
    /// wlroots has already written the new rules into the popup's scheduled
    /// state; re-run your constraint computation and call
    /// [`Runtime::configure_popup`](crate::Runtime::configure_popup) again.
    /// wlroots sends the `xdg_popup.repositioned` event itself off its own token
    /// field — [`Popup::reposition_token`](crate::Popup::reposition_token) lets
    /// you observe it, but **never forge one**.
    fn popup_reposition(&mut self, popup: &Popup<'_>) {
        let _ = popup;
    }

    /// The popup is gone. Only the id is passed, because there is no longer an
    /// object to borrow.
    ///
    /// **`id` may be one you were never told about**, for the same reason
    /// [`OutputHandler::destroyed`] documents: an announcement that arrived
    /// while another handler was running is queued, and a popup created and
    /// destroyed inside that window produces a destroy with no preceding
    /// `new_popup`. Write this so an unknown id is harmless — `remove` on a map,
    /// never indexing.
    ///
    /// wlroots destroys a popup's own children before the popup itself and
    /// emits one of these for each, so a chain arrives here deepest-first.
    fn popup_destroyed(&mut self, id: PopupId) {
        let _ = id;
    }

    /// Xwayland is up: the X server has started and its window manager (`xwm`)
    /// is running. `display_name` is the `:N` to export as `DISPLAY` so X11
    /// children connect to this compositor. The crate has already pointed
    /// Xwayland at its own seat by the time this runs (so the X11 to Wayland
    /// clipboard/primary/DND bridge is live); the compositor's job here is to
    /// publish `DISPLAY` into the environment its session children inherit.
    ///
    /// Added on the same additive terms as
    /// [`SeatHandler::session_lock_changed`](crate::SeatHandler::session_lock_changed):
    /// defaulted, and — like every Xwayland method here — feature-gated behind
    /// `wlr_has_xwayland`, so a build without the Xwayland subsystem never sees
    /// it and an `impl ToplevelHandler for MyState {}` still compiles in both
    /// configurations. These methods live on [`ToplevelHandler`] rather than a
    /// new `XwaylandHandler` trait for the reason this trait's own doc gives
    /// for absorbing wlr-layer-shell: one more defaulted method costs an
    /// implementor nothing, whereas a new supertrait on [`Handlers`] would be a
    /// breaking change to a frozen list.
    ///
    /// `display_name` is `None` on the rare occasion wlroots reports the server
    /// ready with no name string yet set.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_ready(&mut self, display_name: Option<&str>) {
        let _ = display_name;
    }

    /// A new X11 window appeared. It has **no** content surface yet — an X11
    /// window is created before a client attaches a `wlr_surface` to it — so
    /// nothing about its buffer is known, and it is neither mapped nor in the
    /// scene. Record [`XwaylandSurface::id`] here; the handle is valid only for
    /// this call.
    ///
    /// The lifecycle from here is two-phase and distinct from xdg-shell's:
    /// [`xwayland_surface_associate`](ToplevelHandler::xwayland_surface_associate)
    /// when a `wlr_surface` is attached (the crate builds the scene node then),
    /// [`xwayland_surface_mapped`](ToplevelHandler::xwayland_surface_mapped)
    /// when that surface first commits a buffer, and the mirror
    /// `unmapped`/`unassociate`/`destroyed` on the way down. A window may
    /// unassociate and re-associate while keeping its id.
    #[cfg(wlr_has_xwayland)]
    fn new_xwayland_surface(&mut self, surface: &XwaylandSurface<'_>) {
        let _ = surface;
    }

    /// A `wlr_surface` was attached to this X11 window. The crate has already
    /// built the surface's scene node by the time this runs (there is no
    /// `wlr_scene_xdg_surface_create` analogue for X11, so it is a plain
    /// subsurface tree). This is the earliest point the window has content to
    /// size and place.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_surface_associate(&mut self, surface: &XwaylandSurface<'_>) {
        let _ = surface;
    }

    /// The `wlr_surface` went away, but the X11 window lives on and may
    /// re-associate later. The crate has torn its scene node down. Only the
    /// id, because there is no content handle to borrow.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_surface_unassociate(&mut self, id: XwaylandSurfaceId) {
        let _ = id;
    }

    /// The associated surface committed a buffer and should be displayed —
    /// the X11 counterpart of [`mapped`](ToplevelHandler::mapped). The crate
    /// has already inserted the surface into the scene graph by this point, so
    /// positioning it here takes effect on the first frame it appears in.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_surface_mapped(&mut self, surface: &XwaylandSurface<'_>) {
        let _ = surface;
    }

    /// The window should not be displayed any more — a null buffer, or the
    /// surface unassociating. **Not** destruction: a window can unmap and map
    /// again, keeping its id. Only the id, mirroring
    /// [`unmapped`](ToplevelHandler::unmapped).
    #[cfg(wlr_has_xwayland)]
    fn xwayland_surface_unmapped(&mut self, id: XwaylandSurfaceId) {
        let _ = id;
    }

    /// The X11 window is gone. Only the id, for the identical reason
    /// [`toplevel_destroyed`](ToplevelHandler::toplevel_destroyed) documents,
    /// including that **`id` may be one you were never told about**. Write this
    /// so an unknown id is harmless — `remove` on a map, never indexing.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_surface_destroyed(&mut self, id: XwaylandSurfaceId) {
        let _ = id;
    }

    /// The window's title (`_NET_WM_NAME`) changed. The whole handle is passed
    /// so the new [`XwaylandSurface::title`] can be read.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_title_changed(&mut self, surface: &XwaylandSurface<'_>) {
        let _ = surface;
    }

    /// The window's `WM_CLASS` changed. The whole handle is passed so the new
    /// [`XwaylandSurface::class`]/[`instance`](XwaylandSurface::instance) can
    /// be read — the values a compositor maps to `app_id`.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_class_changed(&mut self, surface: &XwaylandSurface<'_>) {
        let _ = surface;
    }

    /// Which decorations the window wants was read, and may have changed
    /// (`_MOTIF_WM_HINTS`). The whole handle is passed so that
    /// [`XwaylandSurface::decorations`] can be read.
    ///
    /// They are read each time that the window asks to be mapped, so this comes
    /// before
    /// [`xwayland_surface_associate`](ToplevelHandler::xwayland_surface_associate),
    /// also for a window that says nothing of it.
    ///
    /// Added in 0.20.44.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_decorations_changed(&mut self, surface: &XwaylandSurface<'_>) {
        let _ = surface;
    }

    /// The client asked to move and/or resize itself — X11 windows
    /// self-position. `geometry` is the requested `x`/`y`/`width`/`height`. The
    /// crate does **not** apply it: a compositor honours it for override-
    /// redirect surfaces and initial dialog placement, then constrains managed
    /// windows through its own layout, answering with
    /// [`Runtime::configure_xwayland_surface`](crate::Runtime::configure_xwayland_surface).
    #[cfg(wlr_has_xwayland)]
    fn xwayland_request_configure(&mut self, id: XwaylandSurfaceId, geometry: Box2D) {
        let _ = (id, geometry);
    }

    /// The client asked to begin an interactive move — the X11 counterpart of
    /// [`request_move`](ToplevelHandler::request_move), carried by
    /// `_NET_WM_MOVERESIZE`. The compositor drives the same interactive-move
    /// grab it uses for xdg toplevels, writing the result back through
    /// [`Runtime::configure_xwayland_surface`](crate::Runtime::configure_xwayland_surface).
    #[cfg(wlr_has_xwayland)]
    fn xwayland_request_move(&mut self, id: XwaylandSurfaceId) {
        let _ = id;
    }

    /// The client asked to begin an interactive resize — the X11 counterpart
    /// of [`request_resize`](ToplevelHandler::request_resize), carried by
    /// `_NET_WM_MOVERESIZE`. `edges` names the edge or corner being dragged.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_request_resize(&mut self, id: XwaylandSurfaceId, edges: Edges) {
        let _ = (id, edges);
    }

    /// The client asked to (un)maximize itself, by changing
    /// `_NET_WM_STATE_MAXIMIZED_{HORZ,VERT}`. `maximized` is the requested
    /// state, read from the window at emission time. The X11 counterpart of
    /// [`request_maximize`](ToplevelHandler::request_maximize); the compositor
    /// reflects the decision back with
    /// [`Runtime::set_xwayland_surface_maximized`](crate::Runtime::set_xwayland_surface_maximized).
    #[cfg(wlr_has_xwayland)]
    fn xwayland_request_maximize(&mut self, id: XwaylandSurfaceId, maximized: bool) {
        let _ = (id, maximized);
    }

    /// The client asked to enter or leave fullscreen, by changing
    /// `_NET_WM_STATE_FULLSCREEN`. `fullscreen` is the requested state, read
    /// from the window at emission time. The X11 counterpart of
    /// [`request_fullscreen`](ToplevelHandler::request_fullscreen).
    #[cfg(wlr_has_xwayland)]
    fn xwayland_request_fullscreen(&mut self, id: XwaylandSurfaceId, fullscreen: bool) {
        let _ = (id, fullscreen);
    }

    /// The client asked to (un)minimize itself. `minimized` is the requested
    /// state, carried inline by the X11 `wlr_xwayland_minimize_event`. The
    /// compositor reflects the decision back with
    /// [`Runtime::set_xwayland_surface_minimized`](crate::Runtime::set_xwayland_surface_minimized).
    #[cfg(wlr_has_xwayland)]
    fn xwayland_request_minimize(&mut self, id: XwaylandSurfaceId, minimized: bool) {
        let _ = (id, minimized);
    }

    /// The client asked to be activated (`_NET_ACTIVE_WINDOW`) — a focus-steal
    /// request. The X11 counterpart of the xdg-activation path; A1 policy is
    /// honour-or-mark-urgent, so a compositor may focus the window or merely
    /// flag it for attention.
    #[cfg(wlr_has_xwayland)]
    fn xwayland_request_activate(&mut self, id: XwaylandSurfaceId) {
        let _ = id;
    }

    /// A surface flipped its override-redirect flag at runtime. The whole
    /// handle is passed — mirroring [`xwayland_title_changed`](ToplevelHandler::xwayland_title_changed)
    /// — so the compositor can read the new
    /// [`override_redirect`](XwaylandSurface::override_redirect) value **and**
    /// the identity (class/title/pid/geometry) it needs to re-model the surface
    /// on the path it is migrating *to*. The compositor must migrate the surface
    /// between the managed-window model (now `false`) and the unmanaged pop-up
    /// path (now `true`).
    #[cfg(wlr_has_xwayland)]
    fn xwayland_override_redirect_changed(&mut self, surface: &XwaylandSurface<'_>) {
        let _ = surface;
    }

    /// A client asked, via `xdg-system-bell-v1`, that the compositor ring the
    /// system bell. `surface` is the surface the client associated with the
    /// request, mapped to this crate's own id — `None` when the client named no
    /// surface, or named one this crate does not track.
    ///
    /// Defaulted to a no-op: wlroots does not make a sound itself (how a
    /// compositor rings a bell — an audible beep, a visual flash, nothing at
    /// all — is entirely its own policy), so a compositor that wants the global
    /// to do anything overrides this.
    ///
    /// Privileged: gate the `xdg_system_bell_v1` global — see the rule in
    /// [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn system_bell_ring(&mut self, surface: Option<SurfaceId>) {
        let _ = surface;
    }

    /// A client assigned (or cleared) this toplevel's icon via
    /// `xdg-toplevel-icon-v1`. `icon` owns the icon: keep it for as long as the
    /// compositor wants to draw it, or drop it to release the reference at
    /// once. `None` means the client reset the toplevel to its default icon.
    ///
    /// wlroots only keeps an icon alive while a reference is held, and the
    /// client may destroy the resource that created it the instant this event
    /// returns — so [`ToplevelIcon`] is a genuine owned handle, not a borrow.
    /// Its [`Clone`] takes another reference and its `Drop` releases one; the
    /// icon is freed when the last goes.
    ///
    /// A handler that ignores icons can leave this defaulted; the crate takes
    /// the reference and, since nothing else keeps it, the icon is released
    /// when this default's `icon` parameter is dropped at the end of the call.
    /// Requires [`Runtime::create_xdg_toplevel_icon_manager`](crate::Runtime::create_xdg_toplevel_icon_manager).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn toplevel_icon_changed(&mut self, toplevel: &Toplevel<'_>, icon: Option<ToplevelIcon>) {
        let _ = (toplevel, icon);
    }

    /// A client set this toplevel's persistence *tag* via
    /// `xdg-toplevel-tag-v1`. `tag` is the untranslated string the compositor
    /// should match against its own window rules; `None` only if wlroots
    /// reported no string at all, which the protocol does not otherwise allow
    /// (the empty string is a real tag and arrives as `Some("")`).
    ///
    /// The string is a copy taken when the signal fired — wlroots does not
    /// store the tag on the toplevel, so there is nothing to re-read later.
    /// Requires [`Runtime::create_xdg_toplevel_tag_manager`](crate::Runtime::create_xdg_toplevel_tag_manager).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn toplevel_tag_changed(&mut self, toplevel: &Toplevel<'_>, tag: Option<&str>) {
        let _ = (toplevel, tag);
    }

    /// A client set this toplevel's human-readable *description* via
    /// `xdg-toplevel-tag-v1`, the translated counterpart of
    /// [`toplevel_tag_changed`](ToplevelHandler::toplevel_tag_changed) — for
    /// display or a screen reader. Same ownership and `None` rules as the tag.
    /// Requires [`Runtime::create_xdg_toplevel_tag_manager`](crate::Runtime::create_xdg_toplevel_tag_manager).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn toplevel_description_changed(&mut self, toplevel: &Toplevel<'_>, description: Option<&str>) {
        let _ = (toplevel, description);
    }

    /// A client asked, through `zwlr_foreign_toplevel_management_v1`, to
    /// activate an exported toplevel. `id` names the handle the compositor
    /// created with
    /// [`Runtime::create_foreign_toplevel`](crate::Runtime::create_foreign_toplevel).
    ///
    /// wlroots does **not** apply this: the client's seat is deliberately not
    /// forwarded (this crate has no seat id), and honoring the request is the
    /// compositor's focus policy — the same shape
    /// [`SeatHandler::request_activate`](crate::SeatHandler::request_activate)
    /// has.
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    /// The same gate covers `close`, `maximize`, `minimize`, `fullscreen`
    /// and `set_rectangle` below.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn foreign_toplevel_activate(&mut self, id: ForeignToplevelId) {
        let _ = id;
    }

    /// A client asked, through `zwlr_foreign_toplevel_management_v1`, that an
    /// exported toplevel be closed. Closing the window is the compositor's call.
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn foreign_toplevel_close(&mut self, id: ForeignToplevelId) {
        let _ = id;
    }

    /// A client asked to (un)maximize an exported toplevel. `maximized` is the
    /// requested target, not a toggle: `true` for `set_maximized`, `false` for
    /// `unset_maximized`. wlroots applies nothing; the compositor answers with
    /// [`ForeignToplevelHandle::set_maximized`](crate::ForeignToplevelHandle::set_maximized)
    /// if it honors the request.
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn foreign_toplevel_maximize(&mut self, id: ForeignToplevelId, maximized: bool) {
        let _ = (id, maximized);
    }

    /// A client asked to (un)minimize an exported toplevel. Same target-not-
    /// toggle contract as
    /// [`foreign_toplevel_maximize`](ToplevelHandler::foreign_toplevel_maximize).
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn foreign_toplevel_minimize(&mut self, id: ForeignToplevelId, minimized: bool) {
        let _ = (id, minimized);
    }

    /// A client asked to (un)fullscreen an exported toplevel. Same
    /// target-not-toggle contract as
    /// [`foreign_toplevel_maximize`](ToplevelHandler::foreign_toplevel_maximize).
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn foreign_toplevel_fullscreen(&mut self, id: ForeignToplevelId, fullscreen: bool) {
        let _ = (id, fullscreen);
    }

    /// A client set a rectangle on one of an exported toplevel's surfaces,
    /// asking the compositor to treat it as the window's interactive area (for
    /// example, the area a taskbar preview should cover). `surface` is the
    /// client-named surface resolved to this crate's own id — `None` when the
    /// surface is not one this crate tracks. `x`/`y`/`width`/`height` are that
    /// surface's surface-local rectangle.
    ///
    /// `surface: None` means the client named a surface this crate never
    /// tracked (never announced through a role it follows, or announced after
    /// this request was already queued). The other theoretical case — a
    /// client-sent null surface — never reaches this handler: wlroots calls
    /// `wlr_surface_from_resource` on the surface unconditionally, which
    /// asserts rather than returning null, so a null kills the compositor
    /// before this event exists (verified against upstream wlroots'
    /// `foreign_toplevel_handle_set_rectangle`; the null arm of the mapping
    /// is defensive only). Treat `None` as "no verified surface" and fall
    /// back to the compositor's policy default (usually: ignore the rectangle
    /// for placement, or apply it to the toplevel as a whole). In particular,
    /// do not treat `None` as proof the client cleared the rectangle, and do
    /// not go looking for the surface elsewhere: the event shape carries no
    /// further identity to look it up by.
    ///
    /// Privileged: gate the `zwlr_foreign_toplevel_manager_v1` global — see the
    /// rule in [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn foreign_toplevel_set_rectangle(
        &mut self,
        id: ForeignToplevelId,
        surface: Option<SurfaceId>,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) {
        let _ = (id, surface, x, y, width, height);
    }

    /// A client committed a batch of `ext_workspace_v1` requests.
    ///
    /// The whole batch is delivered at once, copied out of wlroots' request
    /// list at emission time, because the protocol requires the requests be
    /// processed atomically. Each [`WorkspaceRequest`] names the workspace
    /// and/or group it applies to by this crate's own id — the handles created
    /// with [`Runtime::create_workspace`](crate::Runtime::create_workspace) and
    /// [`Runtime::create_workspace_group`](crate::Runtime::create_workspace_group).
    /// wlroots applies none of them; the compositor answers each with the
    /// matching `WorkspaceHandle`/`WorkspaceGroupHandle` mutator.
    ///
    /// A request that named a workspace destroyed before the commit drained
    /// arrives as [`WorkspaceRequest::Stale`] rather than being dropped — as
    /// does any unknown request discriminant — so an all-stale batch is
    /// distinguishable from an empty commit. The workspace such an entry
    /// names is already gone, so there is nothing to answer for it.
    ///
    /// Requires
    /// [`Runtime::create_ext_workspace_manager`](crate::Runtime::create_ext_workspace_manager).
    ///
    /// Privileged: gate the `ext_workspace_manager_v1` global — see the rule in
    /// [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn workspace_commit(&mut self, requests: &[WorkspaceRequest]) {
        let _ = requests;
    }

    /// A sandbox client committed a `wp_security_context_v1`.
    ///
    /// `context` is the metadata the sandbox engine attached — sandbox-engine
    /// name, application id and instance id — copied out of wlroots at emission
    /// time, so it owns its strings and may be kept after this call. wlroots
    /// has already attached the context to the connections the sandbox will
    /// accept; a compositor resolves one of those later with
    /// [`Runtime::lookup_security_context`](crate::Runtime::lookup_security_context).
    ///
    /// The metadata is a self-asserted claim, not an identity: attribute it
    /// through [`SecurityContext::committing_client`](crate::SecurityContext::committing_client)
    /// — the sandbox-engine connection that committed, valid for this call —
    /// and gate privileged globals on that correlated identity, never on bare
    /// metadata. See [`SecurityContext`](crate::SecurityContext)'s docs for
    /// the full trust model.
    ///
    /// Requires
    /// [`Runtime::create_security_context_manager`](crate::Runtime::create_security_context_manager).
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn security_context_committed(&mut self, context: &crate::SecurityContext) {
        let _ = context;
    }
}

/// Seat, keyboard and pointer input.
///
/// Declared with no methods in 0.20.1 so that [`Handlers`]' supertrait list
/// could freeze; these were added in 0.20.4 — see the guarantee in [`crate`].
///
/// # Panics
///
/// As for [`OutputHandler`]: every method here runs underneath an
/// `extern "C"` frame, so a panic escaping one **aborts the process**.
pub trait SeatHandler {
    /// A key was pressed or released.
    ///
    /// Return `true` if the compositor consumed it — a bound action fired —
    /// and it will **not** be forwarded to the focused client. Return `false`
    /// and the library forwards it, which is what makes typing work.
    ///
    /// Called for releases as well as presses; a compositor that only binds
    /// presses must check [`KeyEvent::pressed`] and return `false` otherwise,
    /// or the matching release never reaches the client and it will believe
    /// the key is still held.
    ///
    /// Also called for a second press of a key that has not been released, which
    /// a client with a virtual keyboard may send. That one is not forwarded,
    /// whatever you return, as `wl_keyboard` has no such thing. Up to 0.20.42 it
    /// was.
    ///
    /// Not called for what an input method that has grabbed the keyboard sends on with
    /// a virtual keyboard of its own: it was called for the key as the user typed it.
    ///
    /// # A key that comes while another handler runs
    ///
    /// Events are queued behind a handler that is already running (see
    /// [`OutputHandler::frame`]'s own note on deferral), and so is this one. The
    /// key waits for your answer all the same, and what is typed after it waits
    /// behind it. Up to 0.20.42 such a key was forwarded whatever you returned.
    ///
    /// It is not forwarded if the session is locked before you were asked.
    ///
    /// # Keys for something that is not there yet
    ///
    /// See [`Runtime::hold_keys`](crate::Runtime::hold_keys).
    fn key(&mut self, event: &KeyEvent<'_>) -> bool {
        let _ = event;
        false
    }

    /// The pointer moved to `(x, y)` in scene coordinates.
    ///
    /// The library has already moved the cursor and updated the client-side
    /// pointer focus before this is called, so an implementor is free to do
    /// nothing at all; this exists for compositors that track the pointer
    /// themselves (for a drag, or a snap preview).
    ///
    /// # The implicit pointer grab
    ///
    /// Since 0.20.27, "updated the client-side pointer focus" has one
    /// exception, and it is the one Wayland requires: **while a pointer
    /// button is held, focus does not move**. The surface the press landed
    /// on keeps receiving every motion — at surface-local coordinates that
    /// follow the cursor's own delta, so they run outside the surface's
    /// extent once the cursor leaves it — and no other surface is entered
    /// until the last button comes back up. That is what lets a client
    /// finish a drag it started (a scrollbar, a slider, a text selection),
    /// and it is the compositor's job: `wlr_seat_pointer_notify_*` defers
    /// only to *explicit* seat grabs. It holds while popups have a grab as
    /// well, so a slider in one can be dragged past its edge. But if a popup
    /// got its grab since the press, as a menu that opens on one, focus moves
    /// between the surfaces of that client, for the user to let go over an item.
    ///
    /// This method is called for every motion regardless, with the cursor's
    /// real scene position — the grab changes what clients see, not what an
    /// implementor is told.
    ///
    /// A drag-and-drop takes precedence and is left entirely to wlroots. A
    /// surface that moves during the press is not tracked: coordinates stay
    /// relative to where it was when the button went down.
    fn pointer_motion(&mut self, x: f64, y: f64, time_msec: u32) {
        let _ = (x, y, time_msec);
    }

    /// A pointer button changed state at `(x, y)` in scene coordinates.
    ///
    /// `button` is a Linux input event code — `BTN_LEFT` is `0x110`.
    ///
    /// The library forwards the button to the focused client after this
    /// returns, unconditionally: unlike keys there is no interception,
    /// because a compositor that wants to swallow a click does it by not
    /// having a client under the pointer, not by filtering.
    ///
    /// # The implicit pointer grab
    ///
    /// Since 0.20.27 the button also drives the implicit pointer grab
    /// described on [`pointer_motion`](SeatHandler::pointer_motion). The
    /// press that takes the seat's button count from zero focuses the
    /// surface under the cursor and then *pins* focus there; the release
    /// that returns it to zero delivers to that same surface first and only
    /// then re-evaluates focus, which is what gives whatever the cursor now
    /// sits over its `enter`. Buttons pressed and released in between move
    /// nothing.
    ///
    /// The practical consequence: a client always sees the release for a
    /// press it saw, wherever the cursor ended up.
    fn pointer_button(&mut self, x: f64, y: f64, button: u32, pressed: bool, time_msec: u32) {
        let _ = (x, y, button, pressed, time_msec);
    }

    /// A pointer scrolled at `(x, y)` in scene coordinates.
    ///
    /// `delta` is in surface-local pixels along `axis`; `delta_discrete` is
    /// the notch count a wheel reported, in the wire protocol's units of
    /// 1/120 of a detent (`0` for a touchpad or any other continuous
    /// source). `source` says which kind of device produced it, which is
    /// what tells a scroll-by-lines apart from a scroll-by-pixels.
    ///
    /// Like [`pointer_button`](SeatHandler::pointer_button), and unlike a
    /// key, the scroll is forwarded to the focused client unconditionally
    /// after this returns — there is no interception, for the same reason:
    /// a compositor that wants to swallow a scroll does it by not having a
    /// client under the pointer.
    ///
    /// Focus is already pinned by the time this runs. An explicit seat grab
    /// (a popup's, a drag's) routes the scroll itself inside wlroots, and
    /// the implicit pointer grab described on
    /// [`pointer_motion`](SeatHandler::pointer_motion) has already pinned
    /// focus for the duration of a chord — so a scroll goes where the chord
    /// went, with no bookkeeping of its own.
    ///
    /// Defaulted to a no-op: a compositor that wants nothing but "scrolling
    /// works" needs to write nothing at all.
    // Seven parameters plus `&mut self`, one for each field a `wl_pointer`
    // scroll carries. Not the signal `too_many_arguments` is usually raising:
    // there is no subset that groups meaningfully, and the alternative — a
    // public `PointerAxisEvent` struct — would make a *defaulted* trait method
    // impossible to override without naming a type that exists for no other
    // reason. `pointer_button` takes its five the same way.
    #[allow(clippy::too_many_arguments)]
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
        let _ = (x, y, axis, delta, delta_discrete, source, time_msec);
    }

    /// A client asks to lock the session. Return whether to let it: a client
    /// that is refused is told `finished`, and everything stays as it was.
    ///
    /// Whoever may lock the session **may also unlock it**, without a password:
    /// what asks the user for one is the client. Without an answer of its own a
    /// compositor lets everyone, so if the locker dies, any client can take its
    /// place and unlock. To hide the global from a client, as
    /// [`set_global_filter`](crate::Runtime::set_global_filter) can, does not
    /// replace this.
    ///
    /// Start the locker yourself, and accept none but that process, by
    /// [`pid`](crate::SessionLockRequest::pid): a child that has not been waited
    /// for keeps its number, though a client that connected before it was started
    /// can have had the same. Refuse a client with a
    /// [`security_context`](crate::SessionLockRequest::security_context) in any
    /// case. If the locker dies, start it again, and do not wait for whoever
    /// comes: the session stays locked meanwhile.
    ///
    /// Asked before anything of the lock takes effect, and so before
    /// [`session_lock_changed`](SeatHandler::session_lock_changed). A lock that
    /// is asked for while no run is there waits for the next, which asks as it
    /// begins. Not asked while another locker lives, as the protocol lets nobody
    /// in then. Defaulted to `true`.
    fn session_lock_requested(&mut self, request: &crate::SessionLockRequest) -> bool {
        let _ = request;
        true
    }

    /// The locker asks to unlock the session. Return whether to let it. If not, the
    /// session stays locked, as after a locker that died: nothing of the desktop is
    /// shown or gets any input, not for a moment, and another locker may take over.
    ///
    /// The one that is refused is not told, as the protocol has nothing for that. Its
    /// request ends the lock for it, with its surfaces. So start another one, or the
    /// user has no way in. This is for when the machine is about to sleep, say, and
    /// must not wake up unlocked.
    ///
    /// Asked before anything of the unlock takes effect, and so before
    /// [`session_lock_changed`](SeatHandler::session_lock_changed). Not asked while no
    /// run is there: the locker is let then. Defaulted to `true`.
    ///
    /// Added in 0.20.43.
    fn session_unlock_requested(&mut self) -> bool {
        true
    }

    /// Whether a keyboard or a pointer that a client brought along counts while the
    /// session is locked. Only by this does one, so that no program can try passwords
    /// at the lock screen, or give the seat its own keymap. **Up to 0.20.42 all of
    /// them did.**
    ///
    /// Let that of a lock screen's own on-screen keyboard, for one, and know it by
    /// [`security_context`](crate::VirtualInput::security_context): see
    /// [`VirtualInput::pid`](crate::VirtualInput::pid) for what the process does not
    /// prove.
    ///
    /// One that does not count is not the seat's keyboard, and nothing that is done
    /// with it goes anywhere: not to the lock screen, not to
    /// [`key`](SeatHandler::key) and its like, and not to idle clients as activity.
    /// The seat's keyboard is the last of the others then, with its own keymap and
    /// modifiers. If there is no other, the seat has none, and the lock screen, which
    /// has the focus all the same, gets the keys of the first that is plugged in.
    ///
    /// What such a device has down as the session is locked is let go of: right after
    /// [`session_lock_changed`](SeatHandler::session_lock_changed) you are told of the
    /// release, at a time of 0. After the unlock all of them count again. You are not
    /// told of the release of what was pressed meanwhile.
    ///
    /// Asked about each as a locker takes the lock, before `session_lock_changed`, and
    /// about one that is made while the session is locked, before
    /// [`virtual_keyboard_created`](SeatHandler::virtual_keyboard_created). The answer
    /// is for as long as that locker has the lock, and after it if it dies. Defaulted
    /// to `false`.
    ///
    /// Added in 0.20.43.
    fn virtual_input_while_locked(&mut self, input: &crate::VirtualInput) -> bool {
        let _ = input;
        false
    }

    /// The session's lock state changed. `locked = true` when a locker takes a
    /// lock (the compositor should suspend its own focus/layout work and stop
    /// painting normal chrome); `locked = false` **only** on a genuine
    /// `unlock` (never when a locker dies — the session stays locked then, so
    /// this is not called on that path). An unlock between two runs, and a lock
    /// that was asked for then, is told at the start of the next, unless the other followed it: what
    /// counts is whether the state is another than was last told. Defaulted to
    /// a no-op.
    ///
    /// The crate has already enforced the security half by the time this runs:
    /// while locked, no normal toplevel or layer surface can take keyboard or
    /// pointer focus regardless of what a handler does here (see
    /// [`Runtime::is_session_locked`](crate::Runtime::is_session_locked)). This
    /// callback is the compositor's cue to stop *its own* bookkeeping, not the
    /// thing that makes the lock safe. It comes before anything of the lock is
    /// on a screen, so it is no cue to suspend the system:
    /// [`session_lock_presented`](SeatHandler::session_lock_presented) is.
    fn session_lock_changed(&mut self, locked: bool) {
        let _ = locked;
    }

    /// Whether the session is locked **and that is on every screen** changed:
    /// the answer of
    /// [`Runtime::session_lock_is_presented`](crate::Runtime::session_lock_is_presented),
    /// which says when that is so. With `true`, the system may be suspended.
    ///
    /// Told between two turns of the event loop, if the answer is another than
    /// was last told, by this run or an earlier one. So it follows
    /// [`session_lock_changed`](SeatHandler::session_lock_changed), and what
    /// changes back within a turn is not told. Defaulted to a no-op.
    fn session_lock_presented(&mut self, presented: bool) {
        let _ = presented;
    }

    /// A client asked to change the cursor image via `cursor-shape-v1`.
    /// Defaulted to a no-op: wlroots does not apply the request itself (its
    /// own doc on `wlr_cursor_shape_manager_v1` says a compositor should
    /// handle this "in the same way as `wlr_seat.events.request_set_cursor`"),
    /// so nothing changes on screen unless a compositor overrides this and
    /// calls [`crate::Runtime::set_cursor_shape`].
    ///
    /// **The crate has already checked who is asking.** Since 0.20.26 this
    /// is delivered only for the client that currently holds the seat's
    /// pointer focus — the check
    /// `wlr_cursor_shape_manager_v1`'s own doc asks for when it says to
    /// handle this "in the same way as `wlr_seat.events.request_set_cursor`"
    /// — so a handler may honour the request unconditionally, and does not
    /// need to hit-test its own model geometry to decide whether the asking
    /// client is really under the pointer. A request from any other client
    /// (including a surfaceless daemon bound to the global) is dropped
    /// before it reaches here. `device`/`serial` remain available to a
    /// compositor with a further policy of its own.
    ///
    /// The shape a handler applies with
    /// [`crate::Runtime::set_cursor_shape`] then *persists* across pointer
    /// motion and is reset by the crate when pointer focus moves away; see
    /// that method's own doc.
    fn request_set_shape(&mut self, device: CursorShapeDevice, serial: u32, shape: CursorShape) {
        let _ = (device, serial, shape);
    }

    /// A client asked, via `xdg-activation-v1`, that a surface be given
    /// focus. `target` is the surface named by the request, mapped to this
    /// crate's own id — `None` if it names no tracked toplevel. `token`
    /// carries the wlroots-validated evidence (serial, seat, requesting
    /// surface) a focus-steal policy decides from.
    ///
    /// Defaulted to a no-op: wlroots does not steal focus itself (the
    /// activation protocol exists precisely so the *compositor* decides
    /// whether an unfocused client's request to be raised is honored), so a
    /// compositor that wants `xdg_activation_v1` to do anything overrides
    /// this and applies its own policy — e.g. focusing `target` only when
    /// [`ActivationToken::has_seat`] is `true`.
    fn request_activate(&mut self, target: Option<ToplevelId>, token: ActivationToken) {
        let _ = (target, token);
    }

    /// An input-method (`zwp_input_method_v2`) created a candidate *popup
    /// surface* — the list an IME shows next to the text cursor. `popup` is the
    /// stable handle for it; the compositor places it in the scene — typically
    /// [`Runtime::add_input_popup_in_band`](crate::Runtime::add_input_popup_in_band)
    /// under the focused text input's cursor rectangle — and re-places it on
    /// [`popup_repositioned`](SeatHandler::popup_repositioned) as the cursor
    /// moves.
    ///
    /// wlroots tracks the surface but the compositor still owns the scene: it
    /// decides where the popup's node sits. Defaulted to a no-op — a compositor
    /// that does not surface IME candidate lists needs to write nothing; the
    /// popup then simply never enters the scene, which is a valid (if
    /// unhelpful) compositor policy.
    ///
    /// Lives on `SeatHandler` rather than a trait of its own so adding it stays
    /// semver-additive: a new supertrait on [`Handlers`] would break every
    /// downstream consumer that does not also implement it (see commit
    /// `f2cc8a9`, which dropped a would-be `SessionLockHandler` for the same
    /// reason). Input-method popups are a seat-focus concern regardless.
    fn new_popup_surface(&mut self, popup: InputPopupSurfaceId) {
        let _ = popup;
    }

    /// An input-method candidate popup surface is gone — its
    /// `zwp_input_method_v2` popup role object was destroyed. The crate has
    /// already torn down the scene node it created for the popup (if any) by
    /// the time this runs, so this is the compositor's cue to drop *its own*
    /// bookkeeping for `popup`; the handle is stale afterwards. Defaulted to a
    /// no-op.
    fn popup_surface_destroyed(&mut self, popup: InputPopupSurfaceId) {
        let _ = popup;
    }

    /// A tracked input-method candidate popup surface needs re-placing — the
    /// focused text-input committed, so the cursor rectangle the compositor
    /// placed the popup against may have moved. Re-run the placement math
    /// (read the fresh anchor from
    /// [`Runtime::focused_text_input_cursor_rectangle`](crate::Runtime::focused_text_input_cursor_rectangle)
    /// and the popup's own extent from
    /// [`Runtime::input_popup_size`](crate::Runtime::input_popup_size)) and
    /// move the node [`Runtime::add_input_popup_in_band`](crate::Runtime::add_input_popup_in_band)
    /// returned. One call per tracked popup, emitted after the relay to the
    /// input-method has settled.
    ///
    /// **`popup` may be one this runtime no longer tracks.** The event is
    /// queued behind a running handler like every other, and a popup destroyed
    /// in between still delivers — the id then only names which popup the
    /// reposition was for. Write this so an unknown id is harmless: every
    /// popup accessor returns `None` for one.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn popup_repositioned(&mut self, popup: InputPopupSurfaceId) {
        let _ = popup;
    }

    /// The bound input-method committed. Notification only — the relay to the
    /// focused text-input has already been forwarded (preedit, commit string,
    /// delete-surrounding as populated, then done) by the time this runs, so
    /// there is nothing left here for a handler to *forward*. Read what the
    /// IME said via
    /// [`Runtime::committed_ime_state`](crate::Runtime::committed_ime_state).
    /// Defaulted to a no-op.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn input_method_committed(&mut self) {}

    /// The bound input-method deactivated. Notification only — the
    /// `deactivate` + `done` sends have already gone out by the time this
    /// runs, so there is nothing left here for a handler to *forward*. Hide
    /// whatever overlay the committed state was showing. Defaulted to a
    /// no-op.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn input_method_deactivated(&mut self) {}

    /// A shortcuts inhibitor announced a state. `active` is `true` when the
    /// inhibitor became active — the compositor should skip its own key
    /// bindings while any inhibitor is active (see
    /// [`Runtime::shortcuts_inhibited`](crate::Runtime::shortcuts_inhibited))
    /// — and `false` when it went inactive or was destroyed. `id` is stable
    /// for the inhibitor's lifetime, keyed by its destroy-listener address
    /// (FIX-3).
    ///
    /// Creation announces the birth state: an inhibitor naming the focused
    /// surface is activated at once and announces `true`; any other
    /// announces `false` until the compositor drives it with
    /// [`Runtime::set_shortcuts_inhibitor_active`](crate::Runtime::set_shortcuts_inhibitor_active).
    /// A deferred delivery may name an inhibitor destroyed in between; like
    /// `popup_surface_destroyed`, the id then only tells the handler *which*
    /// inhibitor the transition was for. Write this so an unknown id is
    /// harmless.
    ///
    /// Lives on `SeatHandler` rather than a trait of its own so adding it
    /// stays semver-additive: a new supertrait on [`Handlers`] would break
    /// every downstream consumer that does not also implement it (see commit
    /// `f2cc8a9`, which dropped a would-be `SessionLockHandler` for the same
    /// reason). Added additively — see the guarantee in [`crate`].
    fn shortcuts_inhibitor_toggled(&mut self, _id: crate::ShortcutsInhibitorId, _active: bool) {}

    /// A tablet tool did something — proximity, motion, tip or button.
    /// Notification only: the id names the hardware tool (keyed by its
    /// address, FIX-3), and whatever the tool reported is forwarded to
    /// clients through its `wlr_tablet_v2_tablet_tool`, not through here.
    /// A deferred delivery may name a tool whose device went away in
    /// between; like `popup_surface_destroyed`, the id then only tells the
    /// handler *which* tool the traffic was for. Write this so an unknown
    /// id is harmless.
    ///
    /// Lives on `SeatHandler` rather than a `TabletHandler` of its own for
    /// the reason `shortcuts_inhibitor_toggled`'s own doc gives: one more
    /// defaulted method costs an implementor nothing, whereas a new
    /// supertrait on [`Handlers`] would be a breaking change to a frozen
    /// list (see commit `f2cc8a9`). Added additively — see the guarantee in [`crate`].
    fn tablet_tool_event(&mut self, _id: crate::TabletToolId) {}

    /// A tablet pad did something — button, ring or strip. Notification
    /// only, on the same terms as
    /// [`tablet_tool_event`](SeatHandler::tablet_tool_event): the id names
    /// the hardware pad, client-bound feedback is driven separately, and an
    /// unknown id must be harmless.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn tablet_pad_event(&mut self, _id: crate::TabletPadId) {}

    /// A client injected a virtual keyboard. Notification only: the id
    /// names the virtual keyboard (keyed by its address — creation = data),
    /// and the seat already gained keyboard capability before this runs, so
    /// there is nothing left here for a handler to *attach*. A deferred
    /// delivery may name a keyboard whose device went away in between; like
    /// `popup_surface_destroyed`, the id then only tells the handler *which*
    /// keyboard the announcement was for. Write this so an unknown id is
    /// harmless.
    ///
    /// Lives on `SeatHandler` rather than a trait of its own for the reason
    /// `shortcuts_inhibitor_toggled`'s own doc gives: one more defaulted
    /// method costs an implementor nothing, whereas a new supertrait on
    /// [`Handlers`] would be a breaking change to a frozen list (see commit
    /// `f2cc8a9`). Added additively — see the guarantee in [`crate`].
    fn virtual_keyboard_created(&mut self, _id: crate::VirtualKeyboardId) {}

    /// A client injected a virtual pointer. Notification only, on the same
    /// terms as
    /// [`virtual_keyboard_created`](SeatHandler::virtual_keyboard_created):
    /// the id names the virtual pointer, the cursor already has the device
    /// attached before this runs, and an unknown id must be harmless.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn virtual_pointer_created(&mut self, _id: crate::VirtualPointerId) {}

    /// A client asked for a seat of its own. The id names the *pending
    /// request*: answer it with
    /// [`Runtime::ready_transient_seat`](crate::Runtime::ready_transient_seat)
    /// or refuse it with
    /// [`Runtime::destroy_transient_seat`](crate::Runtime::destroy_transient_seat)
    /// — either consumes the entry, and an unanswered request leaves the
    /// client waiting. A deferred delivery may name a request already
    /// answered; like `popup_surface_destroyed`, the id then only tells the
    /// handler *which* request the announcement was for. Write this so an
    /// unknown id is harmless.
    ///
    /// Lives on `SeatHandler` rather than a trait of its own for the reason
    /// `shortcuts_inhibitor_toggled`'s own doc gives (see commit `f2cc8a9`).
    /// Added additively — see the guarantee in [`crate`].
    fn transient_seat_requested(&mut self, _id: crate::TransientSeatId) {}

    /// A pointer constraint committed — the client (re)set the constraint's
    /// region, which is the protocol's commit point for constraint state, and
    /// the crate has settled it (re-anchoring the cursor into the new region
    /// when the committing constraint is the active one). Notification only:
    /// the id names the constraint (keyed by its address, FIX-3), and there
    /// is nothing left here for a handler to *apply*. A deferred delivery may
    /// name a constraint destroyed in between; like `popup_surface_destroyed`,
    /// the id then only tells the handler *which* constraint committed.
    /// Write this so an unknown id is harmless.
    ///
    /// Lives on `SeatHandler` rather than a trait of its own for the reason
    /// `shortcuts_inhibitor_toggled`'s own doc gives (see commit `f2cc8a9`).
    /// Added additively — see the guarantee in [`crate`].
    fn pointer_constraint_committed(&mut self, _id: ConstraintId) {}

    /// Unaccelerated relative motion on the seat: the raw device deltas for
    /// one pointer motion, independent of where the absolute cursor is (or
    /// whether it moved at all — a locked pointer still reports). The crate
    /// forwards the same deltas to relative-pointer clients when a manager
    /// exists, so this is the compositor's own cue (a game-style look
    /// control, say), not the thing that makes clients work. Defaulted
    /// to a no-op.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn relative_motion(&mut self, dx: f64, dy: f64, time_msec: u32) {
        let _ = (dx, dy, time_msec);
    }

    /// A pointer gesture began — a swipe, pinch or hold the hardware pointer
    /// announced. Notification only: the id names the announcing pointer
    /// (keyed by its address, FIX-3 — the same discipline
    /// `tablet_tool_event` follows), and the full-fidelity forward to gesture
    /// clients (kind, finger count) has already gone out through the gesture
    /// token by the time this runs, so there is nothing left here for a
    /// handler to *forward*. A deferred delivery may name a pointer whose
    /// device went away in between; like `popup_surface_destroyed`, the id
    /// then only tells the handler *which* pointer the gesture was on. Write
    /// this so an unknown id is harmless.
    ///
    /// Lives on `SeatHandler` rather than a `GestureHandler` of its own for
    /// the reason `shortcuts_inhibitor_toggled`'s own doc gives: one more
    /// defaulted method costs an implementor nothing, whereas a new
    /// supertrait on [`Handlers`] would be a breaking change to a frozen
    /// list (see commit `f2cc8a9`). Added additively — see the guarantee in [`crate`].
    fn gesture_began(&mut self, _id: GestureId) {}

    /// A pointer gesture ended — completed or cancelled (a cancel ends the
    /// gesture exactly like a completion as far as this notification goes).
    /// Notification only, on the same terms as
    /// [`gesture_began`](SeatHandler::gesture_began): the id names the
    /// announcing pointer, the end forward has already gone out, and an
    /// unknown id must be harmless.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn gesture_ended(&mut self, _id: GestureId) {}

    /// A touch point went down — a finger landed. Notification only: the id
    /// is the wire `touch_id` for the point (stable from this down to its
    /// up, so a handler can match the pair), and the down forward to the
    /// touch client has already gone out through the touch token by the
    /// time this runs, so there is nothing left here for a handler to
    /// *forward*. A deferred delivery may name a point already up again in
    /// between; like `popup_surface_destroyed`, the id then only tells the
    /// handler *which* point the down was for. Write this so an unknown id
    /// is harmless.
    ///
    /// Lives on `SeatHandler` rather than a trait of its own for the reason
    /// `shortcuts_inhibitor_toggled`'s own doc gives: one more defaulted
    /// method costs an implementor nothing, whereas a new supertrait on
    /// [`Handlers`] would be a breaking change to a frozen list (see commit
    /// `f2cc8a9`). Added additively — see the guarantee in [`crate`].
    fn touch_down(&mut self, _id: TouchId) {}

    /// A touch point went up — the finger lifted. Notification only, on the
    /// same terms as [`touch_down`](SeatHandler::touch_down): the id names
    /// the point that went up, the up forward (which removes the point) has
    /// already gone out, and an unknown id must be harmless. When the device
    /// died mid-gesture the forward is skipped and only this notification
    /// clears the point.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn touch_up(&mut self, _id: TouchId) {}

    /// A touch gesture was cancelled wholesale. Notification only: the
    /// cancel forward to the touch client has already gone out, so there is
    /// nothing left here for a handler to *forward* — clear whatever
    /// in-flight touch state the down/up notifications built. Carries no
    /// id: the cancel names no single point. When the device died
    /// mid-gesture the forward is skipped and only this notification clears
    /// the state.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn touch_cancelled(&mut self) {}

    /// The seat has no explicit grab any more: a popup's or a drag's is over,
    /// and [`Runtime::seat_has_explicit_grab`](
    /// crate::Runtime::seat_has_explicit_grab) is `false`. The other `focus_*`
    /// methods than that for a popup did nothing until now, so this is the
    /// place to call one that is still due.
    ///
    /// The popups may still be on screen, and the drag's drop is done. This is
    /// called at the end of the event loop's turn in which the grab ended.
    ///
    /// Added additively — see the guarantee in [`crate`].
    fn grab_ended(&mut self) {}

    /// A switch toggled. `on` is the position it toggled to: `true` is on
    /// (lid closed, tablet mode engaged), `false` is off. Notification
    /// only: there is no client forward for switches — no protocol carries
    /// them — so a handler that wants the aggregate reads
    /// [`Runtime::switch_state`](crate::Runtime::switch_state), and one
    /// that wants the lid reading reads its `lid_closed`. A deferred
    /// delivery may name a switch whose device went away in between; like
    /// `popup_surface_destroyed`, the id then only tells the handler
    /// *which* switch toggled. Write this so an unknown id is harmless.
    ///
    /// Lives on `SeatHandler` rather than a trait of its own for the reason
    /// `shortcuts_inhibitor_toggled`'s own doc gives (see commit `f2cc8a9`).
    /// Added additively — see the guarantee in [`crate`].
    fn switch_toggled(&mut self, _id: SwitchId, _on: bool) {
        let _ = (_id, _on);
    }
}

/// Every handler trait at once.
///
/// The bound on [`Backend::run_all`](crate::Backend::run_all), and
/// blanket-implemented, so a consumer never writes `impl Handlers` — they
/// implement whichever of the traits they care about (all methods are
/// defaulted, so an empty `impl` is enough for the rest) and this follows.
///
/// The blanket impl also means this trait cannot be implemented manually: any
/// hand-written impl would overlap it. That is deliberate — it is what keeps
/// the supertrait list, rather than each consumer's idea of it, the contract.
pub trait Handlers:
    OutputHandler + ToplevelHandler + SeatHandler + FdHandler + LoopHandler
{
}

impl<T> Handlers for T where
    T: OutputHandler + ToplevelHandler + SeatHandler + FdHandler + LoopHandler
{
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A consumer implementing nothing at all must still satisfy the trait.
    struct Minimal;
    impl OutputHandler for Minimal {}

    #[test]
    fn every_handler_method_is_defaulted() {
        fn accepts<S: OutputHandler>(_: &S) {}
        accepts(&Minimal);
    }

    /// A consumer implementing nothing at all must satisfy the whole set,
    /// which is what makes `run_all` usable by an output-only consumer.
    struct MinimalAll;
    impl OutputHandler for MinimalAll {}
    impl ToplevelHandler for MinimalAll {}
    impl SeatHandler for MinimalAll {}
    impl FdHandler for MinimalAll {}
    impl LoopHandler for MinimalAll {}

    #[test]
    fn the_blanket_impl_covers_a_state_that_implements_every_trait_emptily() {
        fn accepts<S: Handlers>(_: &S) {}
        accepts(&MinimalAll);
    }

    #[test]
    fn should_stop_defaults_to_never_stopping() {
        let mut m = MinimalAll;
        assert!(!m.should_stop());
    }
}
