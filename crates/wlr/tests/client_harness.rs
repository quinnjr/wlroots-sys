mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use wlr::{Backend, Display, Runtime, Until};

#[derive(Default)]
struct App {
    toplevels: usize,
}

impl wlr::OutputHandler for App {}
impl wlr::ToplevelHandler for App {
    fn new_toplevel(&mut self, _t: &wlr::Toplevel<'_>) {
        self.toplevels += 1;
    }
}
impl wlr::SeatHandler for App {}
impl wlr::FdHandler for App {}
impl wlr::LoopHandler for App {}

#[test]
fn a_real_client_creates_a_toplevel_the_server_observes() {
    let _serial = common::headless_guard();
    common::headless_env();
    common::isolated_runtime_dir(); // XDG_RUNTIME_DIR must exist before the socket is bound
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_xdg_shell(&display, 6).expect("xdg-shell");
    let socket = display.add_socket_auto().expect("socket");

    let handle = common::client::spawn(&socket, |state, qh| state.create_toplevel(qh));

    let mut app = App::default();
    // Drive the server until the client thread finishes rather than for a fixed
    // count. `Until::Turns` is non-blocking, so under load the client may not
    // have been scheduled before any fixed budget of polls runs out; the server
    // would then block in `join` while the client blocks forever in
    // `roundtrip`. `is_finished` couples the two: the loop cannot end before the
    // client is done, and a panicking client marks the handle finished, turning
    // a hang into a clean `join` error.
    while !handle.is_finished() {
        backend
            .run_all(&display, &mut app, &runtime, Until::Turns(50))
            .expect("run_all");
    }
    let events = handle.join().expect("client thread");

    assert_eq!(
        app.toplevels, 1,
        "server should observe exactly one toplevel from the client"
    );
    assert!(
        events.configure_events >= 1,
        "the client should have received an xdg_surface configure"
    );
    assert!(
        events.acked_configures >= 1,
        "the client should have acked the configure it received"
    );
}

/// Stops once its client is finished, as every client-driven test does, or
/// once the rescue thread gives up waiting for that.
struct UntilFinished {
    client: common::client::ClientThread<()>,
    rescued: Arc<AtomicBool>,
}

impl wlr::OutputHandler for UntilFinished {}
impl wlr::ToplevelHandler for UntilFinished {}
impl wlr::SeatHandler for UntilFinished {}
impl wlr::FdHandler for UntilFinished {}
impl wlr::LoopHandler for UntilFinished {
    fn should_stop(&mut self) -> bool {
        self.client.is_finished() || self.rescued.load(Ordering::SeqCst)
    }
}

/// Run a client that disconnects well before its thread ends, and return how
/// the thread ended. The disconnect wakes the server while the client is
/// unfinished, so only a wakeup from [`common::client::ClientThread`] can end
/// the run. Without one the rescue thread ends it, and the test fails rather
/// than hanging.
fn run_a_client_that_outlives_its_connection(panics: bool) -> std::thread::Result<()> {
    let _serial = common::headless_guard();
    common::headless_env();
    let runtime_dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    let path = runtime_dir.join(display.add_socket_auto().expect("socket"));

    let stream = common::connect_socket(&path);
    let client = common::client::ClientThread::spawn(&path, move || {
        drop(stream);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!panics, "the client fails, as the test asked");
    });

    let rescued = Arc::new(AtomicBool::new(false));
    let (ended, run_ended) = std::sync::mpsc::channel::<()>();
    let rescue = std::thread::spawn({
        let rescued = Arc::clone(&rescued);
        move || {
            if run_ended.recv_timeout(Duration::from_secs(10)) == Err(RecvTimeoutError::Timeout) {
                rescued.store(true, Ordering::SeqCst);
                drop(common::connect_socket(&path));
            }
        }
    });

    let mut app = UntilFinished {
        client,
        rescued: Arc::clone(&rescued),
    };
    backend
        .run_all(&display, &mut app, &runtime, Until::Stop)
        .expect("run_all");
    drop(ended);
    rescue.join().expect("rescue thread");
    assert!(
        !rescued.load(Ordering::SeqCst),
        "nothing woke the server after the client finished"
    );
    app.client.join()
}

#[test]
fn a_client_finishing_after_it_disconnects_still_ends_the_run() {
    run_a_client_that_outlives_its_connection(false).expect("client thread");
}

#[test]
fn a_client_panicking_after_it_disconnects_still_ends_the_run() {
    run_a_client_that_outlives_its_connection(true).expect_err("the client panicked");
}

/// Holds the server inside a handler until the client has disconnected and
/// finished, so that the turn's `should_stop` runs with the disconnect still
/// waiting to be dispatched.
struct StallsUntilTheClientEnds {
    client: common::client::ClientThread<()>,
    seen: std::sync::mpsc::Sender<()>,
    stalled: bool,
    destroyed: usize,
}

impl wlr::OutputHandler for StallsUntilTheClientEnds {}
impl wlr::SeatHandler for StallsUntilTheClientEnds {}
impl wlr::FdHandler for StallsUntilTheClientEnds {}
impl wlr::ToplevelHandler for StallsUntilTheClientEnds {
    fn new_toplevel(&mut self, _toplevel: &wlr::Toplevel<'_>) {
        let _ = self.seen.send(());
        let started = std::time::Instant::now();
        while !self.client.has_ended() && started.elapsed() < common::IO_TIMEOUT {
            std::thread::yield_now();
        }
        self.stalled = self.client.has_ended();
    }

    fn toplevel_destroyed(&mut self, _id: wlr::ToplevelId) {
        self.destroyed += 1;
    }
}
impl wlr::LoopHandler for StallsUntilTheClientEnds {
    fn should_stop(&mut self) -> bool {
        self.client.is_finished()
    }
}

#[test]
fn a_run_that_waits_for_its_client_also_sees_it_disconnect() {
    let _serial = common::headless_guard();
    common::headless_env();
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_xdg_shell(&display, 6).expect("xdg-shell");
    let socket = display.add_socket_auto().expect("socket");

    let (seen, client_seen) = std::sync::mpsc::channel();
    let mut app = StallsUntilTheClientEnds {
        client: common::client::spawn_toplevel_until_seen(&socket, client_seen),
        seen,
        stalled: false,
        destroyed: 0,
    };
    backend
        .run_all(&display, &mut app, &runtime, Until::Stop)
        .expect("run_all");
    app.client.join().expect("client thread");

    assert!(
        app.stalled,
        "the client ended while its toplevel was handled"
    );
    assert_eq!(app.destroyed, 1, "the run lasted until the disconnect");
}
