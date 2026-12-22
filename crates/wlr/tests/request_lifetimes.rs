//! What becomes of a client's request when the client is quicker than the
//! compositor's answer, or outlives it.
//!
//! Each test drives a real client in steps, so the server chooses what has
//! happened by when: within a run, and between two runs, when the event loop
//! still frees what a client destroys but nothing of the run is left to hear
//! of it.

mod common;

use std::cell::Cell;
use std::sync::mpsc::{Receiver, Sender, channel};

use common::client::ClientThread;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_compositor, wl_registry, wl_seat, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_v1,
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
        if matches!(event, ext_session_lock_v1::Event::Finished) {
            state.finished = true;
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
}

impl wlr::OutputHandler for App {}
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
}
impl wlr::FdHandler for App {}
impl wlr::LoopHandler for App {}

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

    /// One turn in a run of its own.
    fn run(&mut self) {
        self.backend
            .run_all(self.display, &mut self.app, self.runtime, Until::Turns(5))
            .expect("run_all");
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
        app: App::default(),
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

/// A lock that goes between two runs leaves the session locked, as one that
/// goes in a run does, and the next locker is let in.
#[test]
fn a_session_lock_gone_between_runs_lets_the_next_one_in() {
    fn lock(conn: Connection, steps: &Steps) -> Client {
        let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
        let qh = queue.handle();
        let mut state = Client::default();
        let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
            globals.bind(&qh, 1..=1, ()).expect("session lock");
        let _lock = manager.lock(&qh, ());
        steps.step(&mut queue, &mut state);
        queue.roundtrip(&mut state).expect("roundtrip");
        state
    }
    with_server(|mut server| {
        for _ in 0..2 {
            let driven = server.spawn(lock);
            server.until_next_step(&driven, Server::run);
            assert!(server.runtime.is_session_locked());
            server.until_next_step(&driven, Server::between_runs);
            assert!(server.runtime.is_session_locked());
            assert!(!driven.client.join().expect("client").finished, "refused");
        }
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
