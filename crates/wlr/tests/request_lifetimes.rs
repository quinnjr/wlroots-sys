//! What becomes of a client's request when the client is quicker than the
//! compositor's answer, or outlives it.
//!
//! Each test drives a real client in steps, so the server chooses what has
//! happened by when: within a run, and between two runs, when the event loop
//! still frees what a client destroys but nothing of the run is left to hear
//! of it.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};

use common::client::ClientThread;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use wayland_protocols::ext::transient_seat::v1::client::{
    ext_transient_seat_manager_v1, ext_transient_seat_v1,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1;
use wlr::{
    ActivationToken, ActivationTokenHandle, Backend, Display, Runtime, ToplevelId,
    TransientSeatAnswer, TransientSeatId, Until,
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

#[derive(Default)]
struct App {
    requests: Vec<TransientSeatId>,
    answer: Option<Runtime>,
    answers: Vec<TransientSeatAnswer>,
    token: Option<ActivationTokenHandle>,
    redeemed: usize,
    /// Has the outputs shown.
    screen: Option<Runtime>,
    outputs: usize,
    /// Plug another output in when an fd is ready.
    hotplug: bool,
    /// Plug another output in when asked whether to stop, and stop.
    hotplug_and_stop: bool,
    /// Stop when this client is gone.
    until_gone: Option<Rc<Driven>>,
    /// What the handler was told of the session lock.
    locks: Vec<bool>,
    /// Paints the outputs, and looks at what is painted.
    painter: Option<Painter>,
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
        self.outputs += 1;
    }

    fn frame(&mut self, output: &wlr::Output<'_>) {
        if self.painter.is_some() {
            let screen = self.screen.as_ref().expect("a runtime");
            screen.commit_output(output).expect("commit");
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

    fn session_lock_changed(&mut self, locked: bool) {
        self.locks.push(locked);
    }
}
impl wlr::FdHandler for App {
    fn fd_ready(&mut self, _: wlr::SourceId, _: BorrowedFd<'_>, _: wlr::Readiness) {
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
    /// Whether anything of the desktop, which is red, is in it.
    desktop: bool,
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
        let mut desktop = false;
        for y in 0..(*buffer).height as usize {
            let row = pixels.cast::<u8>().add(y * stride).cast::<u32>();
            for x in 0..(*buffer).width as usize {
                desktop |= row.add(x).read() & 0x00ff_ffff != 0;
            }
        }
        wlr_sys::wlr_buffer_end_data_ptr_access(buffer);
        watch.painted.frames.borrow_mut().push(Frame {
            after: watch.painted.after.get(),
            output: watch.number,
            desktop,
        });
    }
}

impl Drop for FrameWatch {
    fn drop(&mut self) {
        // SAFETY: linked by `Painter::watch`, and dropped before the output.
        unsafe {
            let link = &self.listener.link;
            (*link.prev).next = link.next;
            (*link.next).prev = link.prev;
        }
    }
}

type Change = Box<dyn FnOnce(&Runtime, &[(*mut wlr_sys::wlr_output, wlr::OutputId)])>;

enum Act {
    /// Have the client go on to its next step, or its end.
    Client(Rc<Driven>),
    Do(Change),
}

/// Takes a script through one run, some turns for each act.
struct Painter {
    painted: Rc<Painted>,
    /// Boxed, as each is linked to where it is.
    #[allow(clippy::vec_box)]
    watches: Vec<Box<FrameWatch>>,
    script: VecDeque<(&'static str, Option<Act>)>,
    turns: usize,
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
        let mut waits = false;
        match act {
            Some(Act::Client(driven)) => {
                if self.turns == 0 && driven.waiting.replace(true) {
                    driven.go.send(()).expect("the client waits");
                }
                if driven.done.try_recv().is_ok() || driven.client.has_ended() {
                    *act = None;
                } else {
                    waits = true;
                }
            }
            Some(Act::Do(_)) => {
                if let Some(Act::Do(act)) = act.take() {
                    let outputs: Vec<_> = self.watches.iter().map(|w| (w.output, w.id)).collect();
                    act(runtime, &outputs);
                }
            }
            None => {}
        }
        self.turns += 1;
        if !waits && self.turns > 40 {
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
        let deadline = std::time::Instant::now() + common::IO_TIMEOUT;
        while driven.done.try_recv().is_err() && !driven.client.has_ended() {
            assert!(std::time::Instant::now() < deadline, "the client is stuck");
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

/// An output that came after the first locker is gone has to be covered too.
#[test]
fn the_next_locker_has_to_cover_the_outputs_of_every_run() {
    with_server(|mut server| {
        server.run();
        let driven = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
        server.until_next_step(&driven, Server::run);
        server.hotplug();
        // It knows only the output that was there when it began.
        for _ in 0..3 {
            server.until_next_step(&driven, Server::run);
        }
        assert!(!driven.client.join().expect("client").locked);
        assert!(server.runtime.is_session_locked());
        assert_eq!(server.app.locks, [true]);
    });
}

#[test]
fn a_lock_surface_replaced_between_runs_is_shown() {
    with_server(|mut server| {
        server.run();
        let driven = server.spawn(|conn, steps| lock_screen(conn, steps, true, false));
        server.until_next_step(&driven, Server::run);
        server.until_next_step(&driven, Server::run);
        server.until_next_step(&driven, Server::between_runs);
        server.run();
        server.until_next_step(&driven, Server::run);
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
    for steps in [
        &["lock"][..],
        &["lock", "show", "paint"],
        &["lock", "show", "paint", "die"],
    ] {
        with_server(|mut server| {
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
            let (cue, mut end) = UnixStream::pair().expect("socket pair");
            end.write_all(&[0]).expect("write");
            server.runtime.add_fd(cue.into(), wlr::Interest::READABLE);
            let painted = Rc::new(Painted::default());
            server.app.painter = Some(Painter {
                painted: painted.clone(),
                watches: Vec::new(),
                script,
                turns: 0,
            });
            server
                .backend
                .run_all(server.display, &mut server.app, server.runtime, Until::Stop)
                .expect("run_all");
            assert!(server.runtime.is_session_locked());
            let frames = painted.frames.borrow();
            let mut seen: Vec<Frame> = Vec::new();
            for frame in frames.iter() {
                if !seen.contains(frame) {
                    seen.push(frame.clone());
                }
            }
            let (before, locked): (Vec<_>, Vec<_>) =
                seen.into_iter().partition(|frame| frame.after == "start");
            assert!(before.iter().any(|frame| frame.desktop), "{before:?}");
            let exposed: Vec<_> = locked.iter().filter(|frame| frame.desktop).collect();
            assert!(exposed.is_empty(), "{steps:?}: {exposed:#?}");
            for name in ["resize", "rescale", "move", "enable", "plug in", "raise"] {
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
        let (cue, mut end) = UnixStream::pair().expect("socket pair");
        end.write_all(&[0]).expect("write");
        server.runtime.add_fd(cue.into(), wlr::Interest::READABLE);
        let painted = Rc::new(Painted::default());
        server.app.painter = Some(Painter {
            painted: painted.clone(),
            watches: Vec::new(),
            script,
            turns: 0,
        });
        server
            .backend
            .run_all(server.display, &mut server.app, server.runtime, Until::Stop)
            .expect("run_all");
        assert!(!server.runtime.is_session_locked());
        let frames = painted.frames.borrow();
        let last = frames.last().expect("painted");
        assert!(last.after == "unlock" && last.desktop, "{last:?}");
    });
}

/// The session is locked from the request on, whether or not a run is there to
/// hear it, and the handler of the next one is told.
#[test]
fn a_lock_asked_for_between_runs_is_taken() {
    with_server(|mut server| {
        // Before the first run nothing is on, and nothing to be covered.
        let driven = server.spawn(lock_and_wait);
        server.until_next_step(&driven, Server::between_runs);
        assert!(server.runtime.is_session_locked());
        server.run();
        assert_eq!(server.app.locks, [true]);
        server.until_next_step(&driven, Server::run);
        assert!(driven.client.join().expect("client").locked);

        for _ in 0..2 {
            server.app.locks.clear();
            let driven = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
            server.until_next_step(&driven, Server::between_runs);
            assert!(server.runtime.is_session_locked());

            // Only one is let in, there as in a run.
            let second = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
            for _ in 0..4 {
                server.until_next_step(&second, Server::between_runs);
            }
            let second = second.client.join().expect("client");
            assert!(second.finished && !second.locked, "{second:?}");
            assert!(server.runtime.is_session_locked());

            assert_eq!(server.app.locks, []);
            server.run();
            assert_eq!(server.app.locks, [true]);
            for _ in 0..3 {
                server.until_next_step(&driven, Server::run);
            }
            assert!(driven.client.join().expect("client").locked);
            assert!(!server.runtime.is_session_locked());
            assert_eq!(server.app.locks, [true, false]);
        }
    });
}

/// wlroots asserts that nothing listens to the lock manager or an output when
/// they go.
#[test]
fn a_runtime_may_outlive_the_display_of_its_lock_manager() {
    let _serial = common::headless_guard();
    common::headless_env();
    common::isolated_runtime_dir();
    let runtime = Runtime::new().expect("runtime");
    let display = Display::new().expect("display");
    runtime
        .create_session_lock_manager(&display)
        .expect("session lock");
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

/// A locker is told that the session is locked once it covers the outputs that
/// are on. It could not cover the others, as it is not told of them.
#[test]
fn a_locker_does_not_wait_for_an_output_that_is_off_or_gone() {
    for between_runs in [false, true] {
        for case in ["off before", "off while waiting", "unplugged"] {
            with_server(|mut server| {
                server.run();
                let first = server.runtime.rt_debug_known_outputs()[0];
                let other = |server: &mut Server<'_>| {
                    server.hotplug();
                    let known = server.runtime.rt_debug_known_outputs();
                    known.into_iter().find(|output| *output != first)
                };
                let mut off = None;
                if case == "off before" {
                    off = other(&mut server);
                    turn_on(off.expect("plugged in"), false);
                }
                let driven = server.spawn(|conn, steps| lock_screen(conn, steps, false, false));
                server.until_next_step(&driven, Server::run);
                if case != "off before" {
                    off = other(&mut server);
                }
                let off = off.expect("plugged in");
                server.until_next_step(&driven, Server::run);
                server.until_next_step(&driven, Server::run);
                match case {
                    "off while waiting" => turn_on(off, false),
                    // SAFETY: live, and not used after this.
                    "unplugged" => unsafe { wlr_sys::wlr_output_destroy(off) },
                    _ => {}
                }
                if case != "unplugged" {
                    turn_on(off, true);
                }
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
