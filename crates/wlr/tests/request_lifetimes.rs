//! What becomes of a client's request when the client is quicker than the
//! compositor's answer, or outlives it.
//!
//! Each test drives a real client in steps, so the server chooses what has
//! happened by when: within a run, and between two runs, when the event loop
//! still frees what a client destroys but nothing of the run is left to hear
//! of it.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::mpsc::TryRecvError;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use common::client::ClientThread;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use wayland_protocols::ext::transient_seat::v1::client::{
    ext_transient_seat_manager_v1, ext_transient_seat_v1,
};
use wayland_protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1, wp_security_context_v1,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1;
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};
use wlr::{
    ActivationToken, ActivationTokenHandle, Backend, Display, Runtime, SessionLockRequest,
    ToplevelId, TransientSeatAnswer, TransientSeatId, Until,
};

/// The client's side: what the protocol objects told it.
#[derive(Debug, Default)]
struct Client {
    ready: Option<u32>,
    denied: bool,
    seat_name: Option<String>,
    finished: bool,
    locked: bool,
    /// The size asked of the last lock surface.
    size: Option<(i32, i32)>,
    /// How often a lock surface was asked for a size.
    configures: usize,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Client {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Client {
    fn event(
        state: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Name { name } = event {
            state.seat_name = Some(name);
        }
    }
}

impl Dispatch<ext_transient_seat_v1::ExtTransientSeatV1, ()> for Client {
    fn event(
        state: &mut Self,
        _: &ext_transient_seat_v1::ExtTransientSeatV1,
        event: ext_transient_seat_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_transient_seat_v1::Event::Ready { global_name } => {
                state.ready = Some(global_name);
            }
            ext_transient_seat_v1::Event::Denied => state.denied = true,
            _ => {}
        }
    }
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for Client {
    fn event(
        state: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => state.locked = true,
            ext_session_lock_v1::Event::Finished => state.finished = true,
            _ => {}
        }
    }
}

impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, ()> for Client {
    fn event(
        state: &mut Self,
        surface: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            surface.ack_configure(serial);
            state.size = Some((width as i32, height as i32));
            state.configures += 1;
        }
    }
}

delegate_noop!(Client: ext_transient_seat_manager_v1::ExtTransientSeatManagerV1);
delegate_noop!(Client: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(Client: zwp_text_input_manager_v3::ZwpTextInputManagerV3);
delegate_noop!(Client: ignore zwp_text_input_v3::ZwpTextInputV3);
delegate_noop!(Client: wp_security_context_manager_v1::WpSecurityContextManagerV1);
delegate_noop!(Client: wp_security_context_v1::WpSecurityContextV1);
delegate_noop!(Client: xdg_activation_v1::XdgActivationV1);
delegate_noop!(Client: wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_output::WlOutput);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);

/// The client's end of the steps the server takes it through.
struct Steps {
    go: Receiver<()>,
    done: Sender<()>,
}

impl Steps {
    /// The server has everything asked so far. Report that, and wait to be
    /// told to go on.
    fn step(&self, queue: &mut EventQueue<Client>, state: &mut Client) {
        queue.roundtrip(state).expect("roundtrip");
        self.done.send(()).expect("the server is there");
        self.go.recv().expect("the server goes on");
    }
}

/// A server, the client it takes through its steps, and what it was asked.
struct Server<'d> {
    display: &'d Display,
    backend: &'d Backend<'d>,
    runtime: &'d Runtime,
    app: App,
}

type Once = Box<dyn FnOnce(&Runtime)>;

#[derive(Default)]
struct App {
    requests: Vec<TransientSeatId>,
    answer: Option<Runtime>,
    answers: Vec<TransientSeatAnswer>,
    token: Option<ActivationTokenHandle>,
    redeemed: usize,
    /// Do this when asked whether to stop, once.
    when_asked: Option<Once>,
    /// Stop once this is so.
    until: Option<fn(&App) -> bool>,
    /// Whether an fd that is ready means that it took too long, and it did.
    alarm: bool,
    late: bool,
    /// How often the handler was told of a frame.
    frames: usize,
    /// How often it was asked whether to stop.
    asked: usize,
    /// Answer the requests when asked whether to stop, not as they come.
    answer_late: bool,
    /// Has the outputs shown.
    screen: Option<Runtime>,
    outputs: usize,
    screens: Vec<wlr::SceneOutputId>,
    /// Plug another output in when an fd is ready.
    hotplug: bool,
    /// Plug another output in when asked whether to stop, and stop.
    hotplug_and_stop: bool,
    /// Stop when this client is gone.
    until_gone: Option<Rc<Driven>>,
    /// What the handler was told of the session lock.
    locks: Vec<bool>,
    /// Whether to let a client lock the session, and every one that was asked
    /// about.
    let_in: Option<fn(&SessionLockRequest) -> bool>,
    lockers: Vec<SessionLockRequest>,
    /// What the handler was told of its being on the screens.
    presented: Vec<bool>,
    /// Paints the outputs, and looks at what is painted.
    painter: Option<Painter>,
    /// Paint with the one call or the other.
    by_scene_output: bool,
    /// Leave out as many frames, of any output.
    skip_frames: usize,
    /// Have the backend say that it did not present the first locked frame.
    discard: bool,
}

impl App {
    /// Paint the outputs that were announced to an earlier run, of whose frames
    /// the later ones are not told.
    fn paint(&mut self) {
        for screen in self.screens.clone() {
            if self.skip_frames > 0 {
                self.skip_frames -= 1;
                continue;
            }
            let runtime = self.screen.as_ref().expect("a runtime");
            let options = wlr::SceneOutputStateOptions::new();
            // It fails for one that is off, or gone.
            if runtime.commit_scene_output(screen, &options) == Ok(true) {
                self.painted();
            }
        }
    }

    fn painted(&mut self) {
        let screen = self.screen.as_ref().expect("a runtime");
        if screen.is_session_locked() && std::mem::take(&mut self.discard) {
            // SAFETY: the one output is live, and the event is copied. The
            // backend's own report comes later, and is for the same commit.
            unsafe {
                let raw = screen.rt_debug_known_outputs()[0];
                let mut event: wlr_sys::wlr_output_event_present = std::mem::zeroed();
                event.commit_seq = (*raw).commit_seq;
                wlr_sys::wlr_output_send_present(raw, &raw mut event);
            }
        }
    }
}

impl wlr::OutputHandler for App {
    fn new_output(&mut self, output: &wlr::Output<'_>) {
        let screen = self.screen.as_ref().expect("a runtime");
        if let Some(painter) = &mut self.painter {
            let known = screen.rt_debug_known_outputs();
            let new = known.into_iter().find(|raw| !painter.watches(*raw));
            painter.watch(new.expect("a new one"), output.id());
        }
        output.enable_with_preferred_mode().expect("enable");
        screen.init_output(output).expect("init_output");
        let scene_output = screen.scene_output(output.id()).expect("in the scene");
        self.screens.push(scene_output);
        self.outputs += 1;
    }

    fn frame(&mut self, output: &wlr::Output<'_>) {
        self.frames += 1;
        if self.skip_frames > 0 {
            self.skip_frames -= 1;
        } else {
            let screen = self.screen.as_ref().expect("a runtime");
            if self.by_scene_output {
                let scene_output = screen.scene_output(output.id()).expect("in the scene");
                screen
                    .commit_scene_output(scene_output, &wlr::SceneOutputStateOptions::new())
                    .expect("commit");
            } else {
                screen.commit_output(output).expect("commit");
            }
            self.painted();
        }
    }
}
impl wlr::ToplevelHandler for App {}
impl wlr::SeatHandler for App {
    fn transient_seat_requested(&mut self, id: TransientSeatId) {
        self.requests.push(id);
        if let Some(runtime) = &self.answer {
            self.answers.push(runtime.ready_transient_seat(id));
        }
    }

    fn request_activate(&mut self, _target: Option<ToplevelId>, _token: ActivationToken) {
        self.redeemed += 1;
        drop(self.token.take());
    }

    fn session_lock_requested(&mut self, request: &SessionLockRequest) -> bool {
        self.lockers.push(request.clone());
        self.let_in.is_none_or(|let_in| let_in(request))
    }

    /// The lockers here point with devices of their own.
    fn virtual_input_while_locked(&mut self, _input: &wlr::VirtualInput) -> bool {
        true
    }

    fn session_lock_changed(&mut self, locked: bool) {
        self.locks.push(locked);
    }

    fn session_lock_presented(&mut self, presented: bool) {
        let runtime = self.screen.as_ref().expect("a runtime");
        assert_eq!(runtime.session_lock_is_presented(), presented);
        assert_eq!(self.locks.last(), Some(&runtime.is_session_locked()));
        self.presented.push(presented);
    }
}
impl wlr::FdHandler for App {
    fn fd_ready(&mut self, _: wlr::SourceId, _: BorrowedFd<'_>, _: wlr::Readiness) {
        self.late |= self.alarm;
        if std::mem::take(&mut self.hotplug) {
            plug_in(
                self.screen
                    .as_ref()
                    .expect("a runtime")
                    .rt_debug_known_outputs()[0],
            );
        }
        if let Some(painter) = &mut self.painter {
            painter.turn(self.screen.as_ref().expect("a runtime"));
        }
    }
}
impl wlr::LoopHandler for App {
    fn should_stop(&mut self) -> bool {
        if std::mem::take(&mut self.hotplug_and_stop) {
            plug_in(
                self.screen
                    .as_ref()
                    .expect("a runtime")
                    .rt_debug_known_outputs()[0],
            );
            return true;
        }
        self.asked += 1;
        if let Some(act) = self.when_asked.take() {
            act(self.screen.as_ref().expect("a runtime"));
        }
        if self.until.is_some_and(|until| self.late || until(self)) {
            return true;
        }
        if self.answer_late {
            let runtime = self.screen.as_ref().expect("a runtime");
            for id in self.requests.drain(..) {
                self.answers.push(runtime.ready_transient_seat(id));
            }
        }
        self.painter.as_ref().is_some_and(|p| p.script.is_empty())
            || self
                .until_gone
                .as_ref()
                .is_some_and(|driven| driven.client.has_ended())
    }
}

/// What one output painted.
#[derive(Debug, Clone, PartialEq)]
struct Frame {
    /// What the script had done last.
    after: &'static str,
    output: usize,
    /// How many pixels of each colour, `0xrrggbb`.
    colours: BTreeMap<u32, usize>,
}

const DESKTOP: u32 = 0xff_0000;

impl Frame {
    /// Whether anything of the desktop is in it.
    fn desktop(&self) -> bool {
        self.colours.contains_key(&DESKTOP)
    }
}

#[derive(Default)]
struct Painted {
    after: Cell<&'static str>,
    frames: RefCell<Vec<Frame>>,
}

/// Hears an output's commits, and reads the pixels of each.
#[repr(C)]
struct FrameWatch {
    listener: wlr_sys::wl_listener,
    output: *mut wlr_sys::wlr_output,
    id: wlr::OutputId,
    number: usize,
    painted: Rc<Painted>,
}

unsafe extern "C" fn on_painted(l: *mut wlr_sys::wl_listener, data: *mut std::ffi::c_void) {
    // SAFETY: `l` is the first field of a live `FrameWatch`, and `data` the
    // event of a commit, whose state holds its buffer if it has one.
    unsafe {
        let watch = &*l.cast::<FrameWatch>();
        let state = (*data.cast::<wlr_sys::wlr_output_event_commit>()).state;
        let buffer_bit = wlr_sys::wlr_output_state_field::WLR_OUTPUT_STATE_BUFFER.0;
        if (*state).committed & buffer_bit == 0 || (*state).buffer.is_null() {
            return;
        }
        let buffer = (*state).buffer;
        let (mut pixels, mut format, mut stride) = (std::ptr::null_mut(), 0, 0);
        assert!(wlr_sys::wlr_buffer_begin_data_ptr_access(
            buffer,
            wlr_sys::wlr_buffer_data_ptr_access_flag::WLR_BUFFER_DATA_PTR_ACCESS_READ.0,
            &raw mut pixels,
            &raw mut format,
            &raw mut stride,
        ));
        let mut colours = BTreeMap::new();
        for y in 0..(*buffer).height as usize {
            let row = pixels.cast::<u8>().add(y * stride).cast::<u32>();
            for x in 0..(*buffer).width as usize {
                *colours.entry(row.add(x).read() & 0xff_ffff).or_insert(0) += 1;
            }
        }
        wlr_sys::wlr_buffer_end_data_ptr_access(buffer);
        watch.painted.frames.borrow_mut().push(Frame {
            after: watch.painted.after.get(),
            output: watch.number,
            colours,
        });
    }
}

impl FrameWatch {
    /// Hear no more, as before the output goes.
    fn unlink(&mut self) {
        let own = &raw mut self.listener.link;
        // SAFETY: linked by `Painter::watch` while the output is live, or else
        // to itself, which is left so.
        unsafe {
            (*(*own).prev).next = (*own).next;
            (*(*own).next).prev = (*own).prev;
            (*own).prev = own;
            (*own).next = own;
        }
    }
}

impl Drop for FrameWatch {
    fn drop(&mut self) {
        self.unlink();
    }
}

type Outputs<'a> = &'a [(*mut wlr_sys::wlr_output, wlr::OutputId)];
type Change = Box<dyn FnOnce(&Runtime, Outputs<'_>)>;
type Condition = Box<dyn FnMut(&Runtime, Outputs<'_>) -> Result<(), String>>;

/// Fail with `why` unless `is`.
fn expect(is: bool, why: impl FnOnce() -> String) -> Result<(), String> {
    if is { Ok(()) } else { Err(why()) }
}

enum Act {
    /// Have the client go on to its next step, or its end.
    Client(Rc<Driven>),
    Do(Change),
    /// Wait until this holds.
    Until(Condition),
    /// Unplug the output of this number.
    Unplug(usize),
}

/// Takes a script through one run, some turns for each act once that is done.
struct Painter {
    painted: Rc<Painted>,
    /// Boxed, as each is linked to where it is.
    #[allow(clippy::vec_box)]
    watches: Vec<Box<FrameWatch>>,
    script: VecDeque<(&'static str, Option<Act>)>,
    turns: usize,
    /// By when the act must be done that is waited for.
    deadline: Option<Instant>,
    /// Why the script ended early.
    failure: Option<String>,
}

impl Painter {
    fn watches(&self, output: *mut wlr_sys::wlr_output) -> bool {
        self.watches.iter().any(|watch| watch.output == output)
    }

    fn watch(&mut self, output: *mut wlr_sys::wlr_output, id: wlr::OutputId) {
        let listener = wlr_sys::wl_listener {
            link: wlr_sys::wl_list {
                prev: std::ptr::null_mut(),
                next: std::ptr::null_mut(),
            },
            notify: on_painted,
        };
        self.watches.push(Box::new(FrameWatch {
            listener,
            output,
            id,
            number: self.watches.len(),
            painted: self.painted.clone(),
        }));
        let watch = &raw mut **self.watches.last_mut().expect("just added");
        // SAFETY: the output is live, and the watch stays where it is until it
        // unlinks itself.
        unsafe {
            let head = &raw mut (*output).events.commit.listener_list;
            let link = &raw mut (*watch).listener.link;
            (*link).prev = (*head).prev;
            (*link).next = head;
            (*(*head).prev).next = link;
            (*head).prev = link;
        }
    }

    fn turn(&mut self, runtime: &Runtime) {
        let Some((name, act)) = self.script.front_mut() else {
            return;
        };
        self.painted.after.set(name);
        let mut waits = None;
        match act {
            Some(Act::Client(driven)) => {
                if self.turns == 0 && driven.waiting.replace(true) {
                    driven.go.send(()).expect("the client waits");
                }
                if driven.done.try_recv().is_ok() || driven.client.has_ended() {
                    *act = None;
                } else {
                    waits = Some("the client is stuck".to_owned());
                }
            }
            Some(Act::Until(condition)) => {
                let outputs: Vec<_> = self.watches.iter().map(|w| (w.output, w.id)).collect();
                match condition(runtime, &outputs) {
                    Ok(()) => *act = None,
                    Err(why) => waits = Some(why),
                }
            }
            Some(Act::Do(_)) => {
                if let Some(Act::Do(act)) = act.take() {
                    let outputs: Vec<_> = self.watches.iter().map(|w| (w.output, w.id)).collect();
                    act(runtime, &outputs);
                }
            }
            Some(Act::Unplug(number)) => {
                let watch = &mut self.watches[*number];
                watch.unlink();
                // SAFETY: live until now, and not used after this.
                unsafe { wlr_sys::wlr_output_destroy(watch.output) };
                // Another one may come to be in its place.
                watch.output = std::ptr::null_mut();
                *act = None;
            }
            None => {}
        }
        self.turns += 1;
        if let Some(why) = waits {
            let deadline = *self
                .deadline
                .get_or_insert_with(|| Instant::now() + common::IO_TIMEOUT);
            if Instant::now() >= deadline {
                // A panic here would have to go through the event loop.
                self.failure = Some(format!("{name}: {why}"));
                self.script.clear();
            }
        } else if self.deadline.take().is_some() {
            // What came of it is painted in the turns from here on.
            self.turns = 1;
        } else if self.turns > 40 {
            self.turns = 0;
            self.script.pop_front();
        }
        // The frame timer of an output has its own time.
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

struct Driven {
    client: ClientThread<Client>,
    go: Sender<()>,
    done: Receiver<()>,
    waiting: Cell<bool>,
}

impl Server<'_> {
    fn spawn(&self, body: impl FnOnce(Connection, &Steps) -> Client + Send + 'static) -> Driven {
        let socket = self.display.add_socket_auto().expect("socket");
        let path = common::isolated_runtime_dir().join(socket);
        let stream = common::connect_socket(&path);
        let (go, wait) = channel();
        let (report, done) = channel();
        let client = ClientThread::spawn(&path, move || {
            let conn = Connection::from_socket(stream).expect("wrap socket");
            body(
                conn,
                &Steps {
                    go: wait,
                    done: report,
                },
            )
        });
        Driven {
            client,
            go,
            done,
            waiting: Cell::new(false),
        }
    }

    /// Let the client go on, and turn the loop, by `turn`, until it is at its
    /// next step or gone.
    fn until_next_step(&mut self, driven: &Driven, turn: fn(&mut Self)) {
        if driven.waiting.replace(true) {
            driven.go.send(()).expect("the client waits");
        }
        let deadline = Instant::now() + common::IO_TIMEOUT;
        while driven.done.try_recv().is_err() && !driven.client.has_ended() {
            assert!(Instant::now() < deadline, "the client is stuck");
            turn(self);
        }
        // For a disconnect, which nothing answers.
        turn(self);
        turn(self);
    }

    /// A few turns in a run of their own.
    fn run(&mut self) {
        self.backend
            .run_all(self.display, &mut self.app, self.runtime, Until::Turns(5))
            .expect("run_all");
        self.app.paint();
    }

    /// Run until the locker was told that the session is locked.
    fn until_locked(&mut self) {
        let deadline = Instant::now() + common::IO_TIMEOUT;
        while !self.runtime.rt_debug_locked_sent() {
            assert!(Instant::now() < deadline, "never told");
            self.run();
        }
    }

    /// Plug another output in, during a run.
    fn hotplug(&mut self) {
        let (cue, mut end) = UnixStream::pair().expect("socket pair");
        end.write_all(&[0]).expect("write");
        let source = self.runtime.add_fd(cue.into(), wlr::Interest::READABLE);
        self.app.hotplug = true;
        let before = self.app.outputs;
        self.run();
        assert_eq!(self.app.outputs, before + 1);
        self.runtime.remove_fd(source).expect("still there");
    }

    /// One turn with no run, as a compositor between two of them may take.
    fn between_runs(&mut self) {
        self.display.event_loop().dispatch(1).expect("dispatch");
        self.display.flush_clients().expect("not in a handler");
    }
}

fn with_server(test: impl FnOnce(Server<'_>)) {
    let _serial = common::headless_guard();
    common::headless_env();
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_seat(&display, "seat0").expect("seat");
    runtime
        .create_transient_seat_manager(&display)
        .expect("transient seats");
    runtime
        .create_session_lock_manager(&display)
        .expect("session lock");
    runtime
        .create_text_input_manager(&display)
        .expect("text input");
    runtime
        .create_xdg_activation_manager(&display)
        .expect("activation");
    runtime
        .create_virtual_pointer_manager(&display)
        .expect("virtual pointer");
    test(Server {
        display: &display,
        backend: &backend,
        runtime: &runtime,
        app: App {
            screen: Some(runtime.clone()),
            ..App::default()
        },
    });
}

/// Ask for a transient seat, destroy the request, and disconnect, a step each.
/// At the end, see that the seat of the runtime still answers.
fn ask_and_destroy(conn: Connection, steps: &Steps) -> Client {
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
    let qh = queue.handle();
    let mut state = Client::default();
    let manager: ext_transient_seat_manager_v1::ExtTransientSeatManagerV1 =
        globals.bind(&qh, 1..=1, ()).expect("transient seats");
    let request = manager.create(&qh, ());
    steps.step(&mut queue, &mut state);
    queue
        .roundtrip(&mut state)
        .expect("roundtrip for the answer");
    request.destroy();
    steps.step(&mut queue, &mut state);
    let _seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).expect("wl_seat");
    queue.roundtrip(&mut state).expect("roundtrip for the seat");
    state
}

#[test]
fn a_transient_seat_request_destroyed_in_a_later_run_cannot_be_answered() {
    with_server(|mut server| {
        let driven = server.spawn(ask_and_destroy);
        server.until_next_step(&driven, Server::run);
        let id = server.app.requests[0];
        server.until_next_step(&driven, Server::run);
        assert_eq!(
            server.runtime.ready_transient_seat(id),
            TransientSeatAnswer::Unknown
        );
        assert!(!server.runtime.destroy_transient_seat(id));
        server.until_next_step(&driven, Server::run);
        driven.client.join().expect("client");
    });
}

#[test]
fn a_transient_seat_request_destroyed_between_runs_cannot_be_answered() {
    for refuse in [false, true] {
        with_server(|mut server| {
            let driven = server.spawn(ask_and_destroy);
            server.until_next_step(&driven, Server::run);
            let id = server.app.requests[0];
            server.until_next_step(&driven, Server::between_runs);
            if refuse {
                assert!(!server.runtime.destroy_transient_seat(id));
            } else {
                assert_eq!(
                    server.runtime.ready_transient_seat(id),
                    TransientSeatAnswer::Unknown
                );
            }
            assert_eq!(server.runtime.rt_debug_transient_seat_count(), 0);
            server.until_next_step(&driven, Server::between_runs);
            driven.client.join().expect("client");
        });
    }
}

impl Server<'_> {
    /// Run until `until`, with nothing to wake the loop but what the run does,
    /// for up to a second. Returns whether it was so before that.
    fn run_undisturbed(&mut self, until: fn(&App) -> bool) -> bool {
        let (cue, mut end) = UnixStream::pair().expect("socket pair");
        let source = self.runtime.add_fd(cue.into(), wlr::Interest::READABLE);
        let alarm = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            // The run may be over.
            let _ = end.write_all(&[0]);
        });
        self.app.until = Some(until);
        self.app.alarm = true;
        self.backend
            .run_all(self.display, &mut self.app, self.runtime, Until::Stop)
            .expect("run_all");
        self.app.until = None;
        self.app.alarm = false;
        self.runtime.remove_fd(source).expect("still there");
        self.between_runs();
        alarm.join().expect("alarm");
        !std::mem::take(&mut self.app.late)
    }
}

/// What a run has yet to tell the handler is told before the loop waits, and
/// what the handler makes of it is asked for.
#[test]
fn a_run_does_not_wait_with_something_left_to_tell() {
    with_server(|mut server| {
        server.run();
        without_a_frame(&mut server);

        // It sleeps if there is nothing: once it was asked as the run began,
        // and then the alarm is what wakes it.
        let before = server.app.asked;
        assert!(!server.run_undisturbed(|_| false));
        let asked = server.app.asked - before;
        assert!((2..=4).contains(&asked), "{asked}");

        // An output that has yet to show the lock goes, and with it its timer.
        let driven = server.spawn(lock_and_wait);
        server.until_next_step(&driven, Server::run);
        without_a_frame(&mut server);
        assert_eq!(server.app.presented, []);
        server.app.when_asked = Some(Box::new(|runtime| {
            for output in runtime.rt_debug_known_outputs() {
                // SAFETY: a live output, and not used after this.
                unsafe { wlr_sys::wlr_output_destroy(output) };
            }
        }));
        assert!(server.run_undisturbed(|app| app.presented == [true]));
        server.until_next_step(&driven, Server::between_runs);
        assert!(driven.client.join().expect("client").locked);
        assert!(server.run_undisturbed(|app| app.presented == [true, false]));
    });
}

/// wlroots tells of a frame that was asked for from an idle callback, which
/// libwayland calls just before it waits.
#[test]
fn a_run_does_not_wait_after_an_idle_callback() {
    with_server(|mut server| {
        server.app.skip_frames = usize::MAX;
        assert!(server.run_undisturbed(|app| {
            if app.frames == 1 {
                let runtime = app.screen.as_ref().expect("a runtime");
                // SAFETY: a live output.
                unsafe { wlr_sys::wlr_output_schedule_frame(runtime.rt_debug_known_outputs()[0]) };
            }
            app.frames > 1
        }));
    });
}

/// Where outputs come to overlap during a lock, the topmost lock surface gets
/// the keyboard. It is left where the user put it if they overlapped before.
#[test]
fn the_keyboard_follows_what_covers_its_lock_surface() {
    with_server(|mut server| {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let theirs = shared.clone();
        let driven = Rc::new(server.spawn(|conn, steps| run_locker(conn, steps, theirs)));
        let press = || {
            Act::Do(Box::new(|runtime: &Runtime, _: Outputs<'_>| {
                let down = runtime.inject_touch_down(5.0, 5.0, 1, 0);
                down.expect("on a surface");
                runtime.inject_touch_up(1, 0);
            }))
        };
        let mut script = VecDeque::new();
        let mut act = |name, act| script.push_back((name, Some(act)));
        let place = |at: [(i32, i32); 3]| {
            Act::Do(Box::new(move |runtime: &Runtime, outputs: Outputs<'_>| {
                for (output, (x, y)) in outputs.iter().zip(at) {
                    runtime.set_output_position(output.1, x, y);
                }
            }))
        };
        act("start", Act::Client(driven.clone()));
        for _ in 0..2 {
            act(
                "plug in",
                Act::Do(Box::new(|_, outputs| plug_in(outputs[0].0))),
            );
        }
        act("place", place([(0, 0), (5000, 0), (9000, 0)]));
        act("lock", Act::Client(driven.clone()));
        act("apart", Act::Until(keys_at(0)));
        // Each has its surface by now.
        act(
            "shown",
            Act::Until(Box::new(move |_, _| {
                let sizes = shared.lock().expect("sound").sizes.clone();
                expect(sizes.len() == 3 && !sizes.contains(&(0, 0)), || {
                    format!("{sizes:?}")
                })
            })),
        );
        act("in line", place([(0, 0), (0, 5000), (5000, 0)]));
        act("not over it", Act::Until(keys_at(0)));
        act("over one another", place([(0, 0), (9000, 0), (9200, 0)]));
        act("not over the first", Act::Until(keys_at(0)));
        act("under both", place([(9100, 0), (9000, 0), (9200, 0)]));
        act("the topmost", Act::Until(keys_at(2)));
        act("apart again", place([(0, 0), (5000, 0), (9000, 0)]));
        act("not given back", Act::Until(keys_at(2)));
        act("press the first", press());
        act("has it", Act::Until(keys_at(0)));
        act("over the first", place([(0, 0), (200, 100), (400, 200)]));
        act("covered", Act::Until(keys_at(2)));
        act("press what is left of the first", press());
        act("pressed", Act::Until(keys_at(0)));
        act("move a little", place([(0, 0), (210, 100), (410, 200)]));
        act("not taken again", Act::Until(keys_at(0)));
        act("unlock", Act::Client(driven.clone()));
        server.paint(script);
        assert!(!server.runtime.is_session_locked());
    });
}

/// Ask for a transient seat, and wait for the answer without sending anything
/// that would have the server take another turn.
fn ask_and_listen(conn: Connection, _: &Steps) -> Client {
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
    let qh = queue.handle();
    let mut state = Client::default();
    let manager: ext_transient_seat_manager_v1::ExtTransientSeatManagerV1 =
        globals.bind(&qh, 1..=1, ()).expect("transient seats");
    let _request = manager.create(&qh, ());
    queue.flush().expect("flush");
    let deadline = Instant::now() + common::IO_TIMEOUT / 4;
    while state.ready.is_none() && Instant::now() < deadline {
        if let Some(guard) = queue.prepare_read() {
            // Nothing may have come yet.
            let _ = guard.read();
        }
        queue.dispatch_pending(&mut state).expect("dispatch");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    state
}

/// What `should_stop` causes reaches the clients before the loop waits again.
#[test]
fn an_answer_from_should_stop_is_sent_at_once() {
    with_server(|mut server| {
        // Let the outputs come to rest, so that nothing of theirs wakes the loop.
        server.run();
        without_a_frame(&mut server);
        let driven = Rc::new(server.spawn(ask_and_listen));
        server.app.answer_late = true;
        server.app.until_gone = Some(driven.clone());
        server
            .backend
            .run_all(server.display, &mut server.app, server.runtime, Until::Stop)
            .expect("run_all");
        server.app.until_gone = None;
        assert_eq!(server.app.answers, [TransientSeatAnswer::Answered]);
        let driven = Rc::into_inner(driven).expect("the last one");
        let client = driven.client.join().expect("client");
        assert!(client.ready.is_some(), "never told");
    });
}

#[test]
fn a_transient_seat_request_can_be_answered_after_the_run_that_announced_it() {
    with_server(|mut server| {
        let driven = server.spawn(ask_and_destroy);
        server.until_next_step(&driven, Server::run);
        assert!(
            server
                .runtime
                .destroy_transient_seat(server.app.requests[0])
        );
        server.until_next_step(&driven, Server::between_runs);
        server.until_next_step(&driven, Server::between_runs);
        assert!(driven.client.join().expect("client").denied);
    });
}

#[test]
fn the_seat_outlives_the_transient_seats_answered_with_it() {
    with_server(|mut server| {
        server.app.answer = Some(server.runtime.clone());
        for _ in 0..2 {
            let driven = server.spawn(ask_and_destroy);
            server.until_next_step(&driven, Server::run);
            server.until_next_step(&driven, Server::run);
            server.until_next_step(&driven, Server::run);
            let client = driven.client.join().expect("client");
            assert!(client.ready.is_some(), "{client:?}");
            assert_eq!(client.seat_name.as_deref(), Some("seat0"));
        }
        assert_eq!(server.app.answers, [TransientSeatAnswer::Answered; 2]);
        assert!(server.runtime.set_seat_name("seat1"));
        assert!(server.runtime.destroy_seat());
    });
}

#[test]
fn a_transient_seat_outlives_the_seat_it_was_answered_with() {
    with_server(|mut server| {
        server.app.answer = Some(server.runtime.clone());
        let driven = server.spawn(|conn, steps| {
            let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
            let qh = queue.handle();
            let mut state = Client::default();
            let manager: ext_transient_seat_manager_v1::ExtTransientSeatManagerV1 =
                globals.bind(&qh, 1..=1, ()).expect("transient seats");
            let request = manager.create(&qh, ());
            steps.step(&mut queue, &mut state);
            request.destroy();
            queue.roundtrip(&mut state).expect("still connected");
            state
        });
        server.until_next_step(&driven, Server::run);
        assert_eq!(server.app.answers, [TransientSeatAnswer::Answered]);
        assert!(server.runtime.destroy_seat());
        server.until_next_step(&driven, Server::between_runs);
        assert!(driven.client.join().expect("client").ready.is_some());
    });
}

/// A lock screen, which locks the session, asks for a surface on every output,
/// paints them, and unlocks if it is told that the session is locked, a step
/// each. The surfaces are replaced by new ones first, if `replace`, which is a
/// step more. It goes without unlocking if it `dies`.
fn lock_screen(conn: Connection, steps: &Steps, replace: bool, dies: bool) -> Client {
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
    let qh = queue.handle();
    let mut state = Client::default();
    let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
        globals.bind(&qh, 1..=1, ()).expect("session lock");
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=5, ()).expect("compositor");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("shm");
    let outputs: Vec<wl_output::WlOutput> = globals
        .contents()
        .clone_list()
        .iter()
        .filter(|global| global.interface == "wl_output")
        .map(|global| globals.registry().bind(global.name, 1, &qh, ()))
        .collect();
    let lock = manager.lock(&qh, ());
    steps.step(&mut queue, &mut state);

    let show = |output| {
        let surface = compositor.create_surface(&qh, ());
        let role = lock.get_lock_surface(&surface, output, &qh, ());
        (surface, role)
    };
    let mut shown: Vec<_> = outputs.iter().map(show).collect();
    steps.step(&mut queue, &mut state);
    if replace {
        for (surface, role) in shown.drain(..) {
            role.destroy();
            surface.destroy();
        }
        queue.roundtrip(&mut state).expect("roundtrip");
        state.size = None;
        shown = outputs.iter().map(show).collect();
        steps.step(&mut queue, &mut state);
    }

    queue.roundtrip(&mut state).expect("roundtrip");
    if !state.finished {
        // All headless outputs of these tests that are there from the start
        // have one size, and only those are shown on.
        let (width, height) = state.size.expect("configured");
        let path = common::shm_path_for("lock-screen");
        let file = common::create_shm_backing(&path, (width * height * 4) as u64);
        let _ = std::fs::remove_file(&path);
        let pool = shm.create_pool(file.as_fd(), width * height * 4, &qh, ());
        let format = wl_shm::Format::Argb8888;
        let buffer = pool.create_buffer(0, width, height, width * 4, format, &qh, ());
        for (surface, _) in &shown {
            surface.attach(Some(&buffer), 0, 0);
            surface.commit();
        }
    }
    steps.step(&mut queue, &mut state);

    queue.roundtrip(&mut state).expect("roundtrip");
    if state.finished {
        lock.destroy();
    } else if state.locked && !dies {
        lock.unlock_and_destroy();
    }
    if !dies {
        queue.roundtrip(&mut state).expect("no protocol error");
    }
    state
}

impl Server<'_> {
    /// Take a lock screen that is let in from its start to its end, each step
    /// by `turn` and then a run.
    fn lock_and_unlock(&mut self, turn: fn(&mut Self)) {
        self.app.locks.clear();
        let driven = self.spawn(|conn, steps| lock_screen(conn, steps, false, false));
        self.until_next_step(&driven, Server::run);
        self.until_locked();
        self.until_next_step(&driven, turn);
        self.run();
        self.until_next_step(&driven, turn);
        self.run();
        assert!(self.runtime.is_session_locked());
        self.until_next_step(&driven, turn);
        let client = driven.client.join().expect("client");
        assert!(client.locked);
        assert_eq!(client.configures, 1, "shown once, whatever the run");
        assert!(!self.runtime.is_session_locked());
        self.run();
        assert_eq!(self.app.locks, [true, false]);
    }
}

#[test]
fn a_session_lock_lasts_over_runs_and_between_them() {
    with_server(|mut server| {
        server.run();
        assert_eq!(server.app.outputs, 1);
        server.lock_and_unlock(Server::run);
        server.lock_and_unlock(Server::between_runs);
        // And there is place for the next.
        server.lock_and_unlock(Server::run);
    });
}

/// A run follows a lock from an earlier one as it does its own, and leaves
/// nothing for the run after it.
#[test]
fn one_later_run_takes_a_session_lock_to_its_end() {
    with_server(|mut server| {
        server.run();
        let driven = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
        server.until_next_step(&driven, Server::run);
        server.until_locked();
        for _ in 0..3 {
            driven.go.send(()).expect("the client waits");
        }
        // Always ready, so that the run looks for the end of the client.
        let (cue, mut end) = UnixStream::pair().expect("socket pair");
        end.write_all(&[0]).expect("write");
        server.runtime.add_fd(cue.into(), wlr::Interest::READABLE);
        let driven = Rc::new(driven);
        server.app.until_gone = Some(driven.clone());
        server
            .backend
            .run_all(server.display, &mut server.app, server.runtime, Until::Stop)
            .expect("run_all");
        server.app.until_gone = None;
        assert!(!server.runtime.is_session_locked());
        assert_eq!(server.app.locks, [true, false]);
        let driven = Rc::into_inner(driven).expect("the last one");
        assert!(driven.client.join().expect("client").locked);
    });
}

/// A lock that goes between two runs leaves the session locked, as one that
/// goes in a run does, and the next locker is let in and can unlock.
#[test]
fn a_session_lock_gone_between_runs_lets_the_next_one_in() {
    with_server(|mut server| {
        server.run();
        for turn in [Server::run, Server::between_runs] {
            server.app.locks.clear();
            let driven = server.spawn(|conn, steps| lock_screen(conn, steps, false, true));
            for _ in 0..3 {
                server.until_next_step(&driven, Server::run);
            }
            server.until_locked();
            server.until_next_step(&driven, turn);
            assert!(driven.client.join().expect("client").locked);
            server.run();
            assert!(server.runtime.is_session_locked());
            assert_eq!(server.app.locks, [true], "only an unlock is told");
            server.lock_and_unlock(Server::run);
        }
    });
}

/// Another client could else cover the outputs, all or the one that is new, and
/// unlock the session that the first one locked.
#[test]
fn no_other_locker_is_let_in_while_the_first_one_lives() {
    for hotplug in [false, true] {
        with_server(|mut server| {
            server.run();
            let first = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
            for _ in 0..3 {
                server.until_next_step(&first, Server::run);
            }
            server.until_locked();
            if hotplug {
                server.hotplug();
            }

            let second = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
            for _ in 0..4 {
                server.until_next_step(&second, Server::run);
            }
            let second = second.client.join().expect("client");
            assert!(second.finished && !second.locked, "{second:?}");
            assert!(server.runtime.is_session_locked());
            assert_eq!(server.app.locks, [true]);

            server.until_next_step(&first, Server::run);
            assert!(first.client.join().expect("client").locked);
            assert!(!server.runtime.is_session_locked());
            assert_eq!(server.app.locks, [true, false]);
        });
    }
}

/// Take turns with no frame painted for longer than another one is asked for.
fn without_a_frame(server: &mut Server<'_>) {
    server.app.skip_frames = usize::MAX;
    let end = Instant::now() + std::time::Duration::from_millis(300);
    while Instant::now() < end {
        server.run();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The locker is told as soon as a frame was presented on every output that is
/// on, whatever the run it is from, and not before. It need not show anything.
#[test]
fn a_locker_waits_until_every_output_has_presented_the_lock() {
    with_server(|mut server| {
        server.run();
        server.app.skip_frames = usize::MAX;
        let driven = server.spawn(lock_and_wait);
        server.until_next_step(&driven, Server::run);
        without_a_frame(&mut server);
        assert!(server.runtime.is_session_locked());
        assert!(
            !server.runtime.rt_debug_locked_sent(),
            "nothing was painted"
        );

        // One that comes meanwhile counts, though nothing asks it for a frame
        // but the wait for it.
        let first = server.runtime.rt_debug_known_outputs()[0];
        server.hotplug();
        let known = server.runtime.rt_debug_known_outputs();
        let other = *known.iter().find(|output| **output != first).expect("two");
        turn_on(first, false);
        without_a_frame(&mut server);
        assert!(!server.runtime.rt_debug_locked_sent(), "the new one");
        turn_on(first, true);
        turn_on(other, false);
        without_a_frame(&mut server);
        assert!(!server.runtime.rt_debug_locked_sent(), "the old one");

        // The last one was left out as well, and nothing has changed since.
        assert_eq!(server.app.locks, [true]);
        server.app.skip_frames = 0;
        server.until_locked();
        server.until_next_step(&driven, Server::run);
        assert!(driven.client.join().expect("client").locked);
        assert!(!server.runtime.is_session_locked());
    });
}

/// A frame that the backend discards is followed by another one.
#[test]
fn a_locker_is_told_after_a_frame_that_was_discarded() {
    with_server(|mut server| {
        server.run();
        server.app.discard = true;
        let driven = server.spawn(lock_and_wait);
        server.until_next_step(&driven, Server::run);
        server.until_locked();
        assert!(!server.app.discard);
        server.until_next_step(&driven, Server::run);
        assert!(driven.client.join().expect("client").locked);
    });
}

impl Server<'_> {
    /// Run until the lock is on every screen.
    fn until_presented(&mut self) {
        let deadline = Instant::now() + common::IO_TIMEOUT;
        while !self.runtime.session_lock_is_presented() {
            assert!(Instant::now() < deadline, "never presented");
            self.run();
        }
        self.run();
    }
}

/// The handler is told when the session lock is on every screen that is on, and
/// when it is not any more, whether there is a locker or not. A frame that was
/// discarded is followed by another one after the locker was told, too.
#[test]
fn the_handler_is_told_when_the_lock_is_on_every_screen() {
    for dies in [false, true] {
        with_server(|mut server| {
            server.run();
            assert!(!server.runtime.session_lock_is_presented(), "not locked");
            let driven = server.spawn(move |conn, steps| lock_screen(conn, steps, false, dies));
            for _ in 0..3 {
                server.until_next_step(&driven, Server::run);
            }
            server.until_presented();
            assert!(server.runtime.rt_debug_locked_sent());
            assert_eq!(server.app.presented, [true]);
            if dies {
                server.until_next_step(&driven, Server::run);
                assert!(server.runtime.session_lock_is_presented());
            }

            let output = server.runtime.rt_debug_known_outputs()[0];
            turn_on(output, false);
            assert!(server.runtime.session_lock_is_presented(), "nothing is on");
            server.run();
            assert_eq!(server.app.presented, [true]);
            server.app.discard = true;
            without_a_frame(&mut server);
            turn_on(output, true);
            assert!(!server.runtime.session_lock_is_presented());
            without_a_frame(&mut server);
            assert_eq!(server.app.presented, [true, false]);
            server.app.skip_frames = 0;
            server.until_presented();
            assert!(!server.app.discard);
            assert_eq!(server.app.presented, [true, false, true]);

            server.app.skip_frames = usize::MAX;
            server.hotplug();
            without_a_frame(&mut server);
            assert_eq!(server.app.presented, [true, false, true, false]);
            server.app.skip_frames = 0;
            server.until_presented();
            assert_eq!(server.app.presented, [true, false, true, false, true]);
            assert_eq!(server.app.locks, [true]);
            server.app.presented.clear();

            if !dies {
                // The next run tells of what comes between two.
                server.until_next_step(&driven, Server::between_runs);
                assert!(!server.runtime.session_lock_is_presented());
                assert!(server.app.presented.is_empty());
                server.run();
                assert_eq!(server.app.presented, [false]);
                assert_eq!(server.app.locks, [true, false]);
            }
            driven.client.join().expect("client");
        });
    }
}

#[test]
fn a_lock_surface_replaced_between_runs_is_shown() {
    with_server(|mut server| {
        server.run();
        let driven = server.spawn(|conn, steps| lock_screen(conn, steps, true, false));
        server.app.skip_frames = usize::MAX;
        server.until_next_step(&driven, Server::run);
        server.until_next_step(&driven, Server::run);
        server.until_next_step(&driven, Server::between_runs);
        server.run();
        server.until_next_step(&driven, Server::run);
        // It covers the output, but only in the scene so far.
        without_a_frame(&mut server);
        assert!(!server.runtime.rt_debug_locked_sent());
        server.app.skip_frames = 0;
        server.until_locked();
        server.until_next_step(&driven, Server::run);
        assert!(driven.client.join().expect("client").locked);
        assert!(!server.runtime.is_session_locked());
    });
}

/// The listeners on a text input name the run that made them.
#[test]
fn a_text_input_destroyed_between_runs_is_forgotten() {
    with_server(|mut server| {
        let driven = server.spawn(|conn, steps| {
            let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
            let qh = queue.handle();
            let mut state = Client::default();
            let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).expect("wl_seat");
            let manager: zwp_text_input_manager_v3::ZwpTextInputManagerV3 =
                globals.bind(&qh, 1..=1, ()).expect("text input");
            let input = manager.get_text_input(&seat, &qh, ());
            steps.step(&mut queue, &mut state);
            input.enable();
            input.commit();
            input.destroy();
            queue.roundtrip(&mut state).expect("roundtrip");
            state
        });
        server.until_next_step(&driven, Server::run);
        assert_eq!(server.runtime.rt_debug_text_input_count(), 0);
        server.until_next_step(&driven, Server::between_runs);
        server.run();
        driven.client.join().expect("client");
    });
}

/// wlroots destroys a token once the handler has heard of its redemption, and
/// the handler has no more use for the handle it kept.
#[test]
fn a_token_dropped_by_the_handler_told_of_its_redemption_is_destroyed_once() {
    with_server(|mut server| {
        let token = server.runtime.create_activation_token().expect("token");
        let name = token.name().expect("a live token has one");
        let again = name.clone();
        server.app.token = Some(token);
        let driven = server.spawn(move |conn, steps| {
            let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
            let qh = queue.handle();
            let mut state = Client::default();
            let compositor: wl_compositor::WlCompositor =
                globals.bind(&qh, 1..=5, ()).expect("compositor");
            let activation: xdg_activation_v1::XdgActivationV1 =
                globals.bind(&qh, 1..=1, ()).expect("activation");
            let surface = compositor.create_surface(&qh, ());
            activation.activate(name, &surface);
            steps.step(&mut queue, &mut state);
            state
        });
        server.until_next_step(&driven, Server::run);
        assert_eq!(server.app.redeemed, 1);
        assert!(server.app.token.is_none());
        assert_eq!(server.runtime.find_activation_token(&again), None);
        server.until_next_step(&driven, Server::run);
        driven.client.join().expect("client");
    });
}

impl Server<'_> {
    /// Take `script` through one run. Returns every frame of every output.
    fn paint(&mut self, script: VecDeque<(&'static str, Option<Act>)>) -> Vec<Frame> {
        // Always ready, so that the run goes on.
        let (cue, mut end) = UnixStream::pair().expect("socket pair");
        end.write_all(&[0]).expect("write");
        let source = self.runtime.add_fd(cue.into(), wlr::Interest::READABLE);
        let painted = Rc::new(Painted::default());
        self.app.painter = Some(Painter {
            painted: painted.clone(),
            watches: Vec::new(),
            script,
            turns: 0,
            deadline: None,
            failure: None,
        });
        self.backend
            .run_all(self.display, &mut self.app, self.runtime, Until::Stop)
            .expect("run_all");
        let painter = self.app.painter.take().expect("put there");
        assert_eq!(painter.failure, None);
        self.runtime.remove_fd(source).expect("still there");
        painted.frames.take()
    }
}

/// Commit a state of `output` that `set` fills in.
fn change(output: *mut wlr_sys::wlr_output, set: impl FnOnce(*mut wlr_sys::wlr_output_state)) {
    let mut state = std::mem::MaybeUninit::<wlr_sys::wlr_output_state>::uninit();
    // SAFETY: the output is live, and the state is initialised before use.
    unsafe {
        wlr_sys::wlr_output_state_init(state.as_mut_ptr());
        set(state.as_mut_ptr());
        assert!(wlr_sys::wlr_output_commit_state(output, state.as_ptr()));
        wlr_sys::wlr_output_state_finish(state.as_mut_ptr());
    }
}

fn turn_on(output: *mut wlr_sys::wlr_output, on: bool) {
    // SAFETY: `change` hands out an initialised state.
    change(output, |state| unsafe {
        wlr_sys::wlr_output_state_set_enabled(state, on);
    });
}

/// Plug an output in beside `output`, which is a live one.
fn plug_in(output: *mut wlr_sys::wlr_output) {
    // SAFETY: the backend is live as the output is, and a headless one.
    unsafe {
        assert!(wlr_sys::wlr_output_is_headless(output));
        assert!(!wlr_sys::wlr_headless_add_output((*output).backend, 1280, 720).is_null());
    }
}

/// Everything that puts an output where none was, or makes it show more.
fn change_outputs(script: &mut VecDeque<(&'static str, Option<Act>)>) {
    let mut act = |name, act: Change| {
        script.push_back((name, Some(Act::Do(act))));
    };
    act(
        "resize",
        Box::new(|_, outputs| {
            change(outputs[0].0, |state| {
                // SAFETY: `change` hands out an initialised state.
                unsafe {
                    let (width, height) = ((*outputs[0].0).width, (*outputs[0].0).height);
                    wlr_sys::wlr_output_state_set_custom_mode(state, width + 64, height + 64, 0);
                }
            });
        }),
    );
    act(
        "rescale",
        Box::new(|_, outputs| {
            // SAFETY: as above.
            change(outputs[0].0, |state| unsafe {
                wlr_sys::wlr_output_state_set_scale(state, (*outputs[0].0).scale * 0.75);
            });
        }),
    );
    act(
        "move",
        Box::new(|runtime, outputs| {
            let (x, y, ..) = runtime.output_layout_box(outputs[0].1).expect("shown");
            runtime
                .set_output_position(outputs[0].1, x + 3000, y + 500)
                .expect("moved");
        }),
    );
    act(
        "disable",
        Box::new(|_, outputs| turn_on(outputs[0].0, false)),
    );
    act("enable", Box::new(|_, outputs| turn_on(outputs[0].0, true)));
    act("plug in", Box::new(|_, outputs| plug_in(outputs[0].0)));
}

/// The pixels that every output is given while the session is locked, from the
/// first frame on, have nothing of the desktop: whether the locker has yet to
/// show on them, shows on them, or is gone.
#[test]
fn no_output_paints_the_desktop_while_the_session_is_locked() {
    for (steps, by_scene_output) in [
        (&["lock"][..], false),
        (&["lock"], true),
        (&["lock", "show", "paint"], false),
        (&["lock", "show", "paint", "die"], false),
    ] {
        with_server(|mut server| {
            server.app.by_scene_output = by_scene_output;
            let red = [1.0, 0.0, 0.0, 1.0];
            let desktop = server.runtime.add_rect(20_000, 20_000, red).expect("rect");
            server
                .runtime
                .add_rect_in_band(wlr::Band::Toplevel, 20_000, 20_000, red)
                .expect("rect");
            let driven = Rc::new(server.spawn(|conn, steps| {
                // The desktop is painted first.
                steps.done.send(()).expect("the server is there");
                steps.go.recv().expect("the server goes on");
                lock_screen(conn, steps, false, true)
            }));
            let mut script = VecDeque::new();
            script.push_back(("start", Some(Act::Client(driven.clone()))));
            for step in steps {
                script.push_back((*step, Some(Act::Client(driven.clone()))));
            }
            change_outputs(&mut script);
            script.push_back((
                "raise",
                Some(Act::Do(Box::new(move |runtime, _| {
                    let node = runtime.rect_node(desktop).expect("live");
                    runtime.raise_node_to_top(node).expect("raised");
                    runtime.set_node_enabled(node, true).expect("live");
                    runtime.add_rect(20_000, 20_000, red).expect("rect");
                }))),
            ));
            script.push_back(("end", None));
            let frames = server.paint(script);
            assert!(server.runtime.is_session_locked());
            let mut seen: Vec<Frame> = Vec::new();
            for frame in frames.iter() {
                if !seen.contains(frame) {
                    seen.push(frame.clone());
                }
            }
            let (before, locked): (Vec<_>, Vec<_>) =
                seen.into_iter().partition(|frame| frame.after == "start");
            assert!(before.iter().any(|frame| frame.desktop()), "{before:?}");
            let exposed: Vec<_> = locked.iter().filter(|frame| frame.desktop()).collect();
            assert!(exposed.is_empty(), "{steps:?}: {exposed:#?}");
            for name in [
                "lock", "resize", "rescale", "move", "enable", "plug in", "raise",
            ] {
                assert!(locked.iter().any(|frame| frame.after == name), "{name}");
            }
        });
    }
}

/// What was hidden for the lock is painted once it is over.
#[test]
fn the_desktop_is_painted_again_after_an_unlock() {
    with_server(|mut server| {
        let red = [1.0, 0.0, 0.0, 1.0];
        server.runtime.add_rect(20_000, 20_000, red).expect("rect");
        let driven = Rc::new(server.spawn(|conn, steps| lock_screen(conn, steps, false, false)));
        let mut script = VecDeque::new();
        for step in ["lock", "show", "paint", "unlock"] {
            script.push_back((step, Some(Act::Client(driven.clone()))));
        }
        let frames = server.paint(script);
        assert!(!server.runtime.is_session_locked());
        let last = frames.last().expect("painted");
        assert!(last.after == "unlock" && last.desktop(), "{last:?}");
    });
}

/// A lock that is asked for while there is no run, and so no handler to say who
/// may, is taken by the next.
#[test]
fn a_lock_asked_for_between_runs_is_taken() {
    with_server(|mut server| {
        // Before the first run nothing is on, and nothing to be covered.
        let driven = server.spawn(lock_and_wait);
        server.until_next_step(&driven, Server::between_runs);
        assert!(!server.runtime.is_session_locked());
        server.run();
        assert_eq!(server.app.locks, [true]);
        server.until_next_step(&driven, Server::run);
        assert!(driven.client.join().expect("client").locked);

        for _ in 0..2 {
            server.app.locks.clear();
            let driven = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
            // With its surfaces.
            server.until_next_step(&driven, Server::between_runs);
            server.until_next_step(&driven, Server::between_runs);
            assert!(!server.runtime.is_session_locked());

            // Only the first is let in, there as in a run.
            let second = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
            server.until_next_step(&second, Server::between_runs);
            assert_eq!(server.app.locks, []);
            server.app.lockers.clear();
            server.run();
            assert_eq!(server.app.lockers.len(), 1);
            for _ in 0..3 {
                server.until_next_step(&second, Server::between_runs);
            }
            let second = second.client.join().expect("client");
            assert!(second.finished && !second.locked, "{second:?}");
            assert!(server.runtime.is_session_locked());

            assert_eq!(server.app.locks, [true]);
            server.until_locked();
            for _ in 0..2 {
                server.until_next_step(&driven, Server::run);
            }
            assert!(driven.client.join().expect("client").locked);
            assert!(!server.runtime.is_session_locked());
            assert_eq!(server.app.locks, [true, false]);
        }
    });
}

/// Lock the session if let, and see what comes of it, unlock if that is allowed,
/// and go.
fn try_to_lock(conn: Connection, steps: &Steps) -> Client {
    let client = lock_and_wait(conn, steps);
    assert!(client.locked != client.finished, "{client:?}");
    client
}

impl Server<'_> {
    /// Have a client try to lock the session, by `turn`, and see whether it may.
    fn is_let_in(&mut self, turn: fn(&mut Self)) -> bool {
        let driven = self.spawn(try_to_lock);
        self.until_next_step(&driven, turn);
        let deadline = Instant::now() + std::time::Duration::from_millis(300);
        while !self.runtime.rt_debug_locked_sent() && Instant::now() < deadline {
            self.run();
        }
        self.until_next_step(&driven, Server::run);
        driven.client.join().expect("client").locked
    }
}

/// The handler says who may lock the session, in a run or between two, and what
/// it is told is true. For one that may not nothing changes.
#[test]
fn a_locker_that_the_handler_refuses_is_finished() {
    use std::os::unix::fs::MetadataExt;
    with_server(|mut server| {
        server.run();
        let own = std::fs::metadata("/proc/self").expect("proc");
        for turn in [Server::run, Server::between_runs] {
            server.app.let_in = Some(|_| false);
            assert!(!server.is_let_in(turn));
            assert!(!server.runtime.is_session_locked());
            assert_eq!(server.app.locks, []);
            let request = server.app.lockers.pop().expect("asked");
            assert_eq!(server.app.lockers, [], "once");
            assert_eq!(request.pid(), Some(std::process::id()));
            assert_eq!((request.uid(), request.gid()), (own.uid(), own.gid()));
            assert_eq!(request.security_context(), None);
            assert!(!request.replaces_dead_locker());

            server.app.let_in = Some(|_| true);
            assert!(server.is_let_in(turn));
            server.run();
            assert_eq!(std::mem::take(&mut server.app.locks), [true, false]);
            server.app.lockers.clear();
        }
    });
}

/// Once its locker is dead, no other client unlocks the session unless the
/// handler lets it.
#[test]
fn a_dead_lockers_place_is_not_for_everyone() {
    with_server(|mut server| {
        server.run();
        for turn in [Server::run, Server::between_runs] {
            let driven = server.spawn(|conn, steps| lock_screen(conn, steps, false, true));
            for _ in 0..3 {
                server.until_next_step(&driven, Server::run);
            }
            server.until_locked();
            server.until_next_step(&driven, turn);
            assert!(driven.client.join().expect("client").locked);

            server.app.let_in = Some(|request| !request.replaces_dead_locker());
            assert!(!server.is_let_in(turn));
            assert!(server.runtime.is_session_locked());
            server.app.let_in = Some(SessionLockRequest::replaces_dead_locker);
            assert!(server.is_let_in(turn));
            assert!(!server.runtime.is_session_locked());
            server.app.let_in = None;
        }
    });
}

/// Every lock that waits for a run is asked about, in order, but for those whose
/// client is gone. One that is refused does not keep the next out.
#[test]
fn the_locks_that_wait_for_a_run_are_each_asked_about() {
    with_server(|mut server| {
        server.run();
        let mut lockers = Vec::new();
        for _ in 0..3 {
            let locker = server.spawn(try_to_lock);
            server.until_next_step(&locker, Server::between_runs);
            lockers.push(locker);
        }
        let gone = server.spawn(|conn, steps| {
            // A disconnect in place of the second step.
            let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
            let mut state = Client::default();
            let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
                globals.bind(&queue.handle(), 1..=1, ()).expect("lock");
            manager.lock(&queue.handle(), ());
            steps.step(&mut queue, &mut state);
            state
        });
        server.until_next_step(&gone, Server::between_runs);
        server.until_next_step(&gone, Server::between_runs);
        gone.client.join().expect("client");

        thread_local!(static ASKED: Cell<usize> = const { Cell::new(0) });
        server.app.let_in = Some(|_| ASKED.replace(ASKED.get() + 1) > 0);
        server.run();
        // The third is not asked about, as the second is let in.
        assert_eq!(ASKED.get(), 2);
        assert_eq!(server.app.locks, [true]);
        server.until_locked();
        let locked: Vec<bool> = lockers
            .into_iter()
            .map(|locker| {
                server.until_next_step(&locker, Server::run);
                locker.client.join().expect("client").locked
            })
            .collect();
        assert_eq!(locked, [false, true, false]);
        assert_eq!(server.app.locks, [true, false]);
    });
}

/// The handler can tell a sandboxed client.
#[test]
fn a_lockers_security_context_is_told() {
    with_server(|mut server| {
        server
            .runtime
            .create_security_context_manager(server.display)
            .expect("security context");
        server.run();
        let driven = server.spawn(|conn, steps| {
            let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
            let qh = queue.handle();
            let manager: wp_security_context_manager_v1::WpSecurityContextManagerV1 =
                globals.bind(&qh, 1..=1, ()).expect("security context");
            let path = common::shm_path_for("lock-sandbox");
            let _ = std::fs::remove_file(&path);
            let listener = std::os::unix::net::UnixListener::bind(&path).expect("listen");
            let (_open, close) = UnixStream::pair().expect("socket pair");
            let context = manager.create_listener(listener.as_fd(), close.as_fd(), &qh, ());
            context.set_app_id("org.wlr.jailed".to_owned());
            context.commit();
            queue.roundtrip(&mut Client::default()).expect("roundtrip");
            let inside = UnixStream::connect(&path).expect("connect");
            let _ = std::fs::remove_file(&path);
            try_to_lock(Connection::from_socket(inside).expect("wrap"), steps)
        });
        server.app.let_in = Some(|request| request.security_context().is_none());
        server.until_next_step(&driven, Server::run);
        server.until_next_step(&driven, Server::run);
        assert!(driven.client.join().expect("client").finished);
        let request = server.app.lockers.pop().expect("asked");
        let context = request.security_context().expect("one");
        assert_eq!(context.app_id(), Some("org.wlr.jailed"));
        assert!(server.is_let_in(Server::run), "one that is outside");
    });
}

/// wlroots asserts that nothing listens to the lock manager or the output layout
/// when they go.
#[test]
fn a_runtime_may_outlive_the_display_of_its_lock_manager() {
    let _serial = common::headless_guard();
    common::headless_env();
    common::isolated_runtime_dir();
    let runtime = Runtime::new().expect("runtime");
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime
        .create_session_lock_manager(&display)
        .expect("session lock");
    drop(backend);
    drop(display);
    assert!(!runtime.is_session_locked());
}

/// What `should_stop` causes is told, even if it ends the run.
#[test]
fn an_event_of_the_last_should_stop_is_delivered() {
    with_server(|mut server| {
        server.run();
        let before = server.app.outputs;
        server.app.hotplug_and_stop = true;
        server.run();
        assert_eq!(server.app.outputs, before + 1);
    });
}

fn turn<'d>(between_runs: bool) -> fn(&mut Server<'d>) {
    if between_runs {
        Server::between_runs
    } else {
        Server::run
    }
}

/// A client that locks the session, waits until it is told that it is locked
/// without covering anything, and unlocks.
fn lock_and_wait(conn: Connection, steps: &Steps) -> Client {
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
    let qh = queue.handle();
    let mut state = Client::default();
    let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
        globals.bind(&qh, 1..=1, ()).expect("session lock");
    let lock = manager.lock(&qh, ());
    steps.step(&mut queue, &mut state);
    queue.roundtrip(&mut state).expect("roundtrip");
    if state.locked {
        lock.unlock_and_destroy();
        queue.roundtrip(&mut state).expect("no protocol error");
    }
    state
}

/// A locker does not wait for a frame on an output that shows nothing, whether
/// that is so from the start or comes while it waits, in a run or not.
#[test]
fn a_locker_does_not_wait_for_an_output_that_is_off_or_gone() {
    for between_runs in [false, true] {
        for case in ["off before", "off while waiting", "unplugged"] {
            with_server(|mut server| {
                server.run();
                let first = server.runtime.rt_debug_known_outputs()[0];
                server.hotplug();
                // Not painted from here on.
                server.app.screens.pop();
                let known = server.runtime.rt_debug_known_outputs();
                let off = *known.iter().find(|output| **output != first).expect("two");
                if case == "off before" {
                    turn_on(off, false);
                }
                let driven = server.spawn(lock_and_wait);
                server.until_next_step(&driven, Server::run);
                if case != "off before" {
                    let end = Instant::now() + std::time::Duration::from_millis(300);
                    while Instant::now() < end {
                        server.run();
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    assert!(!server.runtime.rt_debug_locked_sent(), "{case}");
                    match case {
                        "unplugged" => {
                            // SAFETY: live, and not used after this.
                            unsafe { wlr_sys::wlr_output_destroy(off) };
                        }
                        _ => turn_on(off, false),
                    }
                    assert!(server.runtime.rt_debug_locked_sent(), "{case}");
                }
                server.until_locked();
                assert!(server.runtime.is_session_locked());
                server.until_next_step(&driven, turn(between_runs));
                let client = driven.client.join().expect("client");
                assert!(client.locked, "{case}");
                assert!(!server.runtime.is_session_locked());
            });
        }
    }
}

#[test]
fn a_locker_does_not_wait_while_every_output_is_off() {
    for between_runs in [false, true] {
        for before in [true, false] {
            with_server(|mut server| {
                server.run();
                let output = server.runtime.rt_debug_known_outputs()[0];
                if before {
                    turn_on(output, false);
                }
                let driven = server.spawn(lock_and_wait);
                server.until_next_step(&driven, turn(between_runs));
                if !before {
                    turn_on(output, false);
                }
                if between_runs {
                    // Which takes the lock.
                    server.run();
                }
                assert!(server.runtime.is_session_locked());
                server.until_next_step(&driven, turn(between_runs));
                assert!(driven.client.join().expect("client").locked);
                assert!(!server.runtime.is_session_locked());
                server.run();
                let told: &[bool] = if server.app.locks.is_empty() {
                    // It was over before a run could tell of it.
                    &[]
                } else {
                    &[true, false]
                };
                assert_eq!(server.app.locks, told);
            });
        }
    }
}

/// What the test and [`Locker`] tell each other.
#[derive(Default)]
struct Shared {
    /// The size asked for on each output, in the order that they came in.
    sizes: Vec<(i32, i32)>,
    /// Where to point at and press, in the whole layout, and its extent.
    press: Option<(u32, u32, u32, u32)>,
    /// The output whose surface was pressed on last.
    pressed: Option<usize>,
    /// Have the locker do nothing.
    stuck: bool,
    /// Destroy the lock surface on this output, and put another one there.
    replace: Option<usize>,
}

/// A lock screen that shows on every output there is, in another colour each,
/// for as long as it is there.
struct Locker {
    qh: QueueHandle<Self>,
    lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    screens: Vec<LockedScreen>,
    locked: bool,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    pointed: Option<usize>,
    shared: Arc<Mutex<Shared>>,
}

struct LockedScreen {
    global: u32,
    output: wl_output::WlOutput,
    surface: wl_surface::WlSurface,
    role: ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
}

const COLOURS: [u32; 4] = [0x00_ff00, 0x00_00ff, 0x00_ffff, 0x00_7f7f];

impl Locker {
    fn show_on(&mut self, registry: &wl_registry::WlRegistry, global: u32) {
        let (Some(lock), Some(compositor)) = (&self.lock, &self.compositor) else {
            return;
        };
        let number = self.shared.lock().expect("sound").sizes.len();
        self.shared.lock().expect("sound").sizes.push((0, 0));
        let output = registry.bind(global, 1, &self.qh, ());
        let surface = compositor.create_surface(&self.qh, ());
        let role = lock.get_lock_surface(&surface, &output, &self.qh, number);
        self.screens.push(LockedScreen {
            global,
            output,
            surface,
            role,
        });
    }

    /// It is there again only once the server knows that the first is gone.
    fn replace(&mut self, number: usize) {
        let screen = &mut self.screens[number];
        screen.role.destroy();
        screen.surface.destroy();
        let compositor = self.compositor.as_ref().expect("bound");
        let lock = self.lock.as_ref().expect("locked");
        screen.surface = compositor.create_surface(&self.qh, ());
        screen.role = lock.get_lock_surface(&screen.surface, &screen.output, &self.qh, number);
    }

    fn paint(&self, number: usize, width: i32, height: i32) {
        let path = common::shm_path_for("locker");
        let len = width * height * 4;
        let mut file = common::create_shm_backing(&path, len as u64);
        let _ = std::fs::remove_file(&path);
        let row = COLOURS[number]
            .to_ne_bytes()
            .repeat((width * height) as usize);
        file.write_all(&row).expect("write");
        let shm = self.shm.as_ref().expect("bound");
        let pool = shm.create_pool(file.as_fd(), len, &self.qh, ());
        let format = wl_shm::Format::Xrgb8888;
        let buffer = pool.create_buffer(0, width, height, width * 4, format, &self.qh, ());
        let surface = &self.screens[number].surface;
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, width, height);
        surface.commit();
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Locker {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == "wl_output" => state.show_on(registry, name),
            wl_registry::Event::GlobalRemove { name } => {
                for screen in state.screens.iter().filter(|s| s.global == name) {
                    screen.role.destroy();
                    screen.surface.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for Locker {
    fn event(
        state: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.locked |= matches!(event, ext_session_lock_v1::Event::Locked);
    }
}

impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, usize> for Locker {
    fn event(
        state: &mut Self,
        role: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        number: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            role.ack_configure(serial);
            let size = (width as i32, height as i32);
            state.shared.lock().expect("sound").sizes[*number] = size;
            state.paint(*number, size.0, size.1);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Locker {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let points = capabilities
                .into_result()
                .is_ok_and(|c| c.contains(wl_seat::Capability::Pointer));
            if points && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Locker {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { surface, .. } => {
                state.pointed = state.screens.iter().position(|s| s.surface == surface);
            }
            wl_pointer::Event::Leave { .. } => state.pointed = None,
            wl_pointer::Event::Button { .. } => {
                state.shared.lock().expect("sound").pressed = state.pointed;
            }
            _ => {}
        }
    }
}

delegate_noop!(Locker: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(Locker: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(Locker: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(Locker: wl_compositor::WlCompositor);
delegate_noop!(Locker: ignore wl_surface::WlSurface);
delegate_noop!(Locker: ignore wl_output::WlOutput);
delegate_noop!(Locker: ignore wl_shm::WlShm);
delegate_noop!(Locker: wl_shm_pool::WlShmPool);
delegate_noop!(Locker: ignore wl_buffer::WlBuffer);

/// Run a [`Locker`]: it locks at its first step, which ends once it is told that
/// the session is locked, and unlocks at the next.
fn run_locker(conn: Connection, steps: &Steps, shared: Arc<Mutex<Shared>>) -> Client {
    steps.done.send(()).expect("the server is there");
    steps.go.recv().expect("the server goes on");
    let (globals, mut queue) = registry_queue_init::<Locker>(&conn).expect("registry");
    let qh = queue.handle();
    let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
        globals.bind(&qh, 1..=1, ()).expect("session lock");
    let mut state = Locker {
        qh: qh.clone(),
        lock: Some(manager.lock(&qh, ())),
        compositor: Some(globals.bind(&qh, 1..=5, ()).expect("compositor")),
        shm: Some(globals.bind(&qh, 1..=1, ()).expect("shm")),
        screens: Vec::new(),
        locked: false,
        seat: Some(globals.bind(&qh, 1..=5, ()).expect("wl_seat")),
        pointer: None,
        pointed: None,
        shared,
    };
    let pointers: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 =
        globals.bind(&qh, 1..=1, ()).expect("virtual pointer");
    let mouse = pointers.create_virtual_pointer(state.seat.as_ref(), &qh, ());
    let mut there = globals.contents().clone_list();
    there.sort_by_key(|global| global.name);
    for global in there.iter().filter(|g| g.interface == "wl_output") {
        state.show_on(globals.registry(), global.name);
    }
    let mut told = false;
    let deadline = Instant::now() + common::IO_TIMEOUT;
    loop {
        if told {
            match steps.go.try_recv() {
                Ok(()) => break,
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => panic!("the server is gone"),
            }
        } else {
            assert!(Instant::now() < deadline, "never told");
        }
        if state.shared.lock().expect("sound").stuck {
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }
        let replace = state.shared.lock().expect("sound").replace.take();
        if let Some(number) = replace {
            state.replace(number);
        }
        let press = state.shared.lock().expect("sound").press.take();
        if let Some((x, y, width, height)) = press {
            mouse.motion_absolute(0, x, y, width, height);
            mouse.frame();
            for pressed in [
                wl_pointer::ButtonState::Pressed,
                wl_pointer::ButtonState::Released,
            ] {
                mouse.button(0, 0x110, pressed);
                mouse.frame();
            }
        }
        queue.roundtrip(&mut state).expect("no protocol error");
        if state.locked && !told {
            told = true;
            steps.done.send(()).expect("the server is there");
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    state.lock.take().expect("locked").unlock_and_destroy();
    queue.roundtrip(&mut state).expect("no protocol error");
    Client {
        locked: state.locked,
        ..Client::default()
    }
}

/// That the lock surface on the output of this number has the keyboard.
fn keys_at(on: usize) -> Condition {
    Box::new(move |runtime, outputs| {
        let at = runtime.output_layout_box(outputs[on].1);
        let at = at.map(|(x, y, ..)| (x, y));
        let keys = runtime.keyboard_focus_position();
        expect(keys.is_some() && keys == at, || {
            format!("the keys go to {keys:?}, not {at:?}")
        })
    })
}

/// Where outputs overlap, the newest lock surface is on top, and that is the one
/// that the user types into.
#[test]
fn the_topmost_lock_surface_has_the_keyboard() {
    with_server(|mut server| {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let theirs = shared.clone();
        let driven = Rc::new(server.spawn(|conn, steps| run_locker(conn, steps, theirs)));
        let mut script = VecDeque::new();
        let mut act = |name, act| script.push_back((name, Some(act)));
        act("start", Act::Client(driven.clone()));
        for _ in 0..3 {
            act(
                "plug in",
                Act::Do(Box::new(|_, outputs| plug_in(outputs[0].0))),
            );
        }
        act(
            "place",
            Act::Do(Box::new(|runtime, outputs| {
                for (output, x) in outputs.iter().zip([0, 200, 5000, 9000]) {
                    runtime.set_output_position(output.1, x, x / 2);
                }
            })),
        );
        act("lock", Act::Client(driven.clone()));
        act("the second is over the first", Act::Until(keys_at(1)));
        act(
            "press",
            Act::Do(Box::new(|runtime, _| {
                let down = runtime.inject_touch_down(5005.0, 2505.0, 1, 0);
                down.expect("on a surface");
                runtime.inject_touch_up(1, 0);
            })),
        );
        act("pressed", Act::Until(keys_at(2)));
        act("unplug", Act::Unplug(2));
        act("the second is over the first still", Act::Until(keys_at(1)));
        act("unlock", Act::Client(driven.clone()));
        server.paint(script);
        assert!(!server.runtime.is_session_locked());
    });
}

/// The user can always type a password: whenever the lock surface that has the
/// keyboard goes, another one gets it, or the next one that comes.
#[test]
fn the_keyboard_does_not_go_with_a_lock_surface() {
    with_server(|mut server| {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let theirs = shared.clone();
        let driven = Rc::new(server.spawn(|conn, steps| run_locker(conn, steps, theirs)));
        let mut script = VecDeque::new();
        let mut act = |name, act| script.push_back((name, Some(act)));
        // For when no output is left to plug another in beside.
        let backend = Rc::new(Cell::new(std::ptr::null_mut::<wlr_sys::wlr_backend>()));
        let plug_in = || {
            let backend = backend.clone();
            Act::Do(Box::new(move |_: &Runtime, outputs: Outputs<'_>| {
                if backend.get().is_null() {
                    // SAFETY: no output is unplugged yet, so this one is live.
                    backend.set(unsafe { (*outputs[0].0).backend });
                }
                // SAFETY: the backend is a headless one, and outlives the run.
                unsafe { wlr_sys::wlr_headless_add_output(backend.get(), 1280, 720) };
            }))
        };
        let replace = |number| {
            let shared = shared.clone();
            Act::Do(Box::new(move |_: &Runtime, _: Outputs<'_>| {
                shared.lock().expect("sound").replace = Some(number);
            }))
        };
        let nowhere = || -> Condition {
            Box::new(|runtime, _| {
                let keys = runtime.keyboard_focus_position();
                expect(keys.is_none(), || format!("the keys go to {keys:?}"))
            })
        };
        act("start", Act::Client(driven.clone()));
        act("plug in", plug_in());
        act("lock", Act::Client(driven.clone()));
        act("the first", Act::Until(keys_at(0)));

        // Destroyed by the client.
        act("replace the first", replace(0));
        act("the second has it", Act::Until(keys_at(1)));
        act("replace the second", replace(1));
        act("the first has it again", Act::Until(keys_at(0)));

        // Unplugged.
        act("unplug the first", Act::Unplug(0));
        act("the second has it then", Act::Until(keys_at(1)));
        act("plug the first in again", plug_in());
        act("the second keeps it", Act::Until(keys_at(1)));
        act("unplug the second", Act::Unplug(1));
        act("the new one has it", Act::Until(keys_at(2)));

        // The only one there is.
        act("replace the only one", replace(2));
        act("so has the one in its place", Act::Until(keys_at(2)));
        act("unplug the last", Act::Unplug(2));
        act("none has it", Act::Until(nowhere()));
        act("plug one in", plug_in());
        act("the last one has it", Act::Until(keys_at(3)));
        act("unlock", Act::Client(driven.clone()));
        server.paint(script);
        assert!(!server.runtime.is_session_locked());
    });
}

/// Each lock surface is on its own output, wherever that is and whatever size
/// it has there, and stays so while the outputs change. What the user does on
/// one reaches the surface there, keys included.
#[test]
fn every_output_shows_its_own_lock_surface() {
    with_server(|mut server| {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let theirs = shared.clone();
        let driven = Rc::new(server.spawn(|conn, steps| run_locker(conn, steps, theirs)));
        let mut script = VecDeque::new();
        script.push_back(("start", Some(Act::Client(driven.clone()))));
        let mut act = |name, act: Change| script.push_back((name, Some(Act::Do(act))));
        act("plug in", Box::new(|_, outputs| plug_in(outputs[0].0)));
        act(
            "place",
            Box::new(|runtime, outputs| {
                runtime.set_output_position(outputs[0].1, 100, 50);
                runtime.set_output_position(outputs[1].1, 2000, 300);
            }),
        );
        script.push_back(("lock", Some(Act::Client(driven.clone()))));

        // Wait for the right sizes to be asked for, and have the output `on`
        // pressed.
        let look = |on: usize, there: &'static [usize]| -> Condition {
            let shared = shared.clone();
            Box::new(move |runtime, outputs| {
                let mut shared = shared.lock().expect("sound");
                let bounds = |number: usize| {
                    let bounds = runtime.output_layout_box(outputs[number].1);
                    bounds.expect("in the layout")
                };
                for number in there {
                    let (.., width, height) = bounds(*number);
                    let size = shared.sizes.get(*number);
                    expect(size == Some(&(width, height)), || {
                        format!("{number} was asked for {size:?}, not {width}x{height}")
                    })?;
                }
                let all: Vec<_> = there.iter().map(|number| bounds(*number)).collect();
                let left = all.iter().map(|b| b.0).min().expect("some");
                let top = all.iter().map(|b| b.1).min().expect("some");
                let right = all.iter().map(|b| b.0 + b.2).max().expect("some");
                let bottom = all.iter().map(|b| b.1 + b.3).max().expect("some");
                let (x, y, width, height) = bounds(on);
                shared.pressed = None;
                shared.press = Some((
                    (x + width / 2 - left) as u32,
                    (y + height / 2 - top) as u32,
                    (right - left) as u32,
                    (bottom - top) as u32,
                ));
                Ok(())
            })
        };
        let pressed = |on: usize| -> Condition {
            let shared = shared.clone();
            let mut keys = keys_at(on);
            Box::new(move |runtime, outputs| {
                let pressed = shared.lock().expect("sound").pressed;
                expect(pressed == Some(on), || {
                    format!("{pressed:?} was pressed, not {on}")
                })?;
                keys(runtime, outputs)
            })
        };
        let stuck = |stuck| -> Change {
            let shared = shared.clone();
            Box::new(move |_, _| shared.lock().expect("sound").stuck = stuck)
        };
        script.push_back(("look", Some(Act::Until(keys_at(0)))));
        // The client shows on both by the time that it presses on one.
        script.push_back(("look", Some(Act::Until(look(0, &[0, 1])))));
        script.push_back(("look", Some(Act::Until(pressed(0)))));
        let changes: [(&'static str, Change); 7] = [
            (
                "scale 2",
                Box::new(|_, outputs| {
                    // SAFETY: `change` hands out an initialised state, here and
                    // below.
                    change(outputs[1].0, |state| unsafe {
                        wlr_sys::wlr_output_state_set_scale(state, 2.0);
                    });
                }),
            ),
            (
                "scale 1.5",
                Box::new(|_, outputs| {
                    change(outputs[1].0, |state| unsafe {
                        wlr_sys::wlr_output_state_set_scale(state, 1.5);
                    });
                }),
            ),
            (
                "rotate",
                Box::new(|_, outputs| {
                    change(outputs[1].0, |state| unsafe {
                        wlr_sys::wlr_output_state_set_transform(
                            state,
                            wlr_sys::wl_output_transform::WL_OUTPUT_TRANSFORM_90,
                        );
                    });
                }),
            ),
            (
                "move",
                Box::new(|runtime, outputs| {
                    runtime.set_output_position(outputs[1].1, 3000, 1000);
                }),
            ),
            (
                "resize",
                Box::new(|_, outputs| {
                    change(outputs[1].0, |state| unsafe {
                        wlr_sys::wlr_output_state_set_custom_mode(state, 800, 600, 0);
                    });
                }),
            ),
            // The surface on the first one is still as wide as both.
            (
                "side by side",
                Box::new(|runtime, outputs| {
                    change(outputs[0].0, |state| unsafe {
                        wlr_sys::wlr_output_state_set_scale(state, 2.0);
                    });
                    runtime.set_output_position(outputs[1].1, 740, 50);
                }),
            ),
            // The same the other way round, as the later surface is on top.
            (
                "swapped",
                Box::new(|runtime, outputs| {
                    change(outputs[1].0, |state| unsafe {
                        wlr_sys::wlr_output_state_set_scale(state, 3.0);
                    });
                    runtime.set_output_position(outputs[0].1, 1000, 50);
                    runtime.set_output_position(outputs[1].1, 800, 50);
                }),
            ),
        ];
        for (name, change) in changes {
            // What is painted before the locker catches up is in the frames.
            let mut act = |name, act| script.push_back((name, Some(act)));
            act("look", Act::Do(stuck(true)));
            act(name, Act::Do(change));
            act("look", Act::Do(stuck(false)));
            act("look", Act::Until(look(1, &[0, 1])));
            act("look", Act::Until(pressed(1)));
        }
        let mut act = |name, act| script.push_back((name, Some(act)));
        act("look", Act::Until(look(0, &[0, 1])));
        act("look", Act::Until(pressed(0)));
        // As a button press does, so does a touch.
        act(
            "look",
            Act::Do(Box::new(|runtime, outputs| {
                let (x, y, ..) = runtime.output_layout_box(outputs[1].1).expect("shown");
                let (x, y) = (f64::from(x + 5), f64::from(y + 5));
                runtime.inject_touch_down(x, y, 1, 0).expect("on a surface");
                runtime.inject_touch_up(1, 0);
            })),
        );
        act("look", Act::Until(keys_at(1)));
        act("look", Act::Until(look(0, &[0, 1])));
        act("look", Act::Until(pressed(0)));
        act("look", Act::Until(look(1, &[0, 1])));
        act("look", Act::Until(pressed(1)));
        act("unplug", Act::Unplug(1));
        act("look", Act::Until(keys_at(0)));
        act(
            "plug in again",
            Act::Do(Box::new(|_, outputs| plug_in(outputs[0].0))),
        );
        act("look", Act::Until(look(2, &[0, 2])));
        act("look", Act::Until(pressed(2)));
        script.push_back(("unlock", Some(Act::Client(driven.clone()))));

        let frames = server.paint(script);
        assert!(!server.runtime.is_session_locked());
        let mut settled = [0; 3];
        for (at, frame) in frames.iter().enumerate() {
            if ["start", "plug in", "place", "unlock"].contains(&frame.after) {
                continue;
            }
            for (number, colour) in COLOURS.iter().enumerate() {
                let foreign = number != frame.output && frame.colours.contains_key(colour);
                assert!(!foreign, "{frame:?}");
            }
            // The last before the next change is what it settles on. The edges
            // are not quite of the colour, at a scale of 1.5.
            let next = frames[at + 1..].iter().find(|f| f.output == frame.output);
            if next.is_none_or(|next| ![frame.after, "look"].contains(&next.after)) {
                let own = frame.colours.get(&COLOURS[frame.output]);
                let all: usize = frame.colours.values().sum();
                assert!(own.is_some_and(|own| own * 100 > all * 98), "{frame:?}");
                settled[frame.output] += 1;
            }
        }
        // One for the lock and one for each change that shows on it.
        assert!(
            settled[0] >= 2 && settled[1] >= 5 && settled[2] >= 1,
            "{settled:?}"
        );
    });
}
