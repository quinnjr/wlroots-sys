//! `Toplevel::window_geometry` and `Toplevel::configure_pending`, against a
//! real client.
//!
//! The client maps with a window geometry inset into its buffer; the server
//! reads it back at that commit, then asks for a new size and must see a
//! configure pending until the client has acked it and committed.

mod common;

use std::thread::JoinHandle;

use wlr::{Backend, Box2D, Display, Runtime, Until};

#[derive(Default)]
struct Probe {
    /// `(window_geometry, configure_pending)` at each commit with a buffer.
    mapped_commits: Vec<(Box2D, bool)>,
    /// `configure_pending` right after the server asked for a new size.
    pending_after_request: Option<bool>,
}

struct App {
    probe: Probe,
    client: Option<JoinHandle<common::client::ClientEvents>>,
    runtime: Runtime,
    resized: bool,
}

impl wlr::OutputHandler for App {
    fn new_output(&mut self, output: &wlr::Output<'_>) {
        let _ = output.enable_with_preferred_mode();
        let _ = self.runtime.init_output(output);
    }
}

impl wlr::ToplevelHandler for App {
    fn surface_committed(&mut self, surface: &wlr::Surface<'_>) {
        let Some(toplevel) = wlr::Toplevel::from_surface(surface) else {
            return;
        };
        if surface.current_size() == (0, 0) {
            return; // the bufferless initial commit
        }
        self.probe
            .mapped_commits
            .push((toplevel.window_geometry(), toplevel.configure_pending()));
        if !self.resized {
            self.resized = true;
            self.runtime.set_toplevel_size(toplevel.id(), 30, 20);
            self.probe.pending_after_request = Some(toplevel.configure_pending());
        }
    }
}

impl wlr::SeatHandler for App {}
impl wlr::FdHandler for App {}
impl wlr::LoopHandler for App {
    fn should_stop(&mut self) -> bool {
        self.client.as_ref().is_some_and(|h| h.is_finished())
    }
}

#[test]
fn a_toplevels_window_geometry_and_pending_configure_read_back() {
    let _serial = common::headless_guard();
    common::headless_env();
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_xdg_shell(&display, 6).expect("xdg-shell");
    runtime.create_seat(&display, "test-seat").expect("seat");
    let socket = display.add_socket_auto().expect("socket");

    let mut app = App {
        probe: Probe::default(),
        client: Some(common::client::spawn_window_geometry(&socket)),
        runtime: runtime.clone(),
        resized: false,
    };
    backend
        .run_all(&display, &mut app, &runtime, Until::Stop)
        .expect("run_all");
    let events = app
        .client
        .take()
        .expect("client handle")
        .join()
        .expect("client thread");
    let probe = &app.probe;

    assert!(
        events.acked_configures >= 2,
        "the client acked the initial configure and the resize"
    );
    let geometry = Box2D {
        x: 4,
        y: 6,
        width: 50,
        height: 40,
    };
    assert_eq!(
        probe.mapped_commits.first(),
        Some(&(geometry, false)),
        "the mapping commit reads the declared geometry, with the initial configure acked"
    );
    assert_eq!(
        probe.pending_after_request,
        Some(true),
        "a size request leaves a configure pending until the client acks it"
    );
    assert_eq!(
        probe.mapped_commits.last().map(|(_, pending)| *pending),
        Some(false),
        "after the client acks and commits, nothing is pending"
    );
    assert!(probe.mapped_commits.len() >= 2);
}
