//! That the state an X11 client asks for before its window is mapped is told
//! and kept, with a real Xwayland and a client that speaks X11 to it.
//!
//! Where Xwayland cannot be started this tests nothing, and says so, whether or
//! not the output of tests is captured. It fails instead on CI if Xwayland is
//! installed there, and anywhere with `WLR_REQUIRE_XWAYLAND=1`.
#![cfg(wlr_has_xwayland)]

mod common;

use std::io::Write;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::x11::{Client, skip};
use wlr::{Backend, Display, Runtime, Until, XwaylandSurface};

/// What the handler was told of, and which of maximized, minimized and
/// fullscreen the window asked for then.
type Told = (&'static str, [bool; 3]);

/// As [`Told`], with whether it wants a title bar and borders in the first two.
const DECORATIONS: &str = "decorations";

fn requested(surface: &XwaylandSurface<'_>) -> [bool; 3] {
    let state = surface.requested();
    [state.maximized, state.minimized, state.fullscreen]
}

/// What the client does, given what the handler is told of its window.
type Script = Box<dyn FnOnce(Client, Receiver<Told>) + Send>;

struct App {
    told: Sender<Told>,
    /// Until Xwayland is there.
    client: Option<(Script, Receiver<Told>)>,
    thread: Option<JoinHandle<()>>,
    deadline: Instant,
}

impl App {
    fn tell(&self, what: &'static str, surface: &XwaylandSurface<'_>) {
        // wlroots has windows of its own, which are of this kind.
        if !surface.override_redirect() {
            let _ = self.told.send((what, requested(surface)));
        }
    }
}

impl wlr::OutputHandler for App {}
impl wlr::SeatHandler for App {}
impl wlr::FdHandler for App {}
impl wlr::ToplevelHandler for App {
    fn xwayland_ready(&mut self, display: Option<&str>) {
        let number = display.expect("a display").to_owned();
        let (client, told) = self.client.take().expect("ready once");
        self.deadline = Instant::now() + Duration::from_secs(30);
        self.thread = Some(std::thread::spawn(move || {
            client(Client::connect(&number), told);
        }));
    }

    fn xwayland_surface_associate(&mut self, surface: &XwaylandSurface<'_>) {
        self.tell("associate", surface);
    }

    fn xwayland_decorations_changed(&mut self, surface: &XwaylandSurface<'_>) {
        if !surface.override_redirect() {
            let wants = surface.decorations();
            let wants = [wants.title, wants.border, false];
            let _ = self.told.send((DECORATIONS, wants));
        }
    }

    fn xwayland_surface_mapped(&mut self, surface: &XwaylandSurface<'_>) {
        self.tell("mapped", surface);
    }
}
impl wlr::LoopHandler for App {
    fn should_stop(&mut self) -> bool {
        // The run does not wait for events, so that it ends in time.
        std::thread::sleep(Duration::from_millis(1));
        let done = self.thread.as_ref().is_some_and(JoinHandle::is_finished);
        done || Instant::now() > self.deadline
    }
}

/// Run `client` in a thread against a compositor with Xwayland.
fn with_client(client: impl FnOnce(Client, Receiver<Told>) + Send + 'static) {
    let _serial = common::headless_guard();
    common::headless_env();
    let _dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_seat(&display, "seat0").expect("seat");
    if let Err(error) = runtime.create_xwayland(&display, false) {
        skip(&error.to_string());
        return;
    }
    let (told, hears) = channel();
    let mut app = App {
        told,
        client: Some((Box::new(client), hears)),
        thread: None,
        deadline: Instant::now() + Duration::from_secs(10),
    };
    // One run, as a window is known to no other than that which announced it.
    backend
        .run_all(&display, &mut app, &runtime, Until::Turns(u32::MAX))
        .expect("run_all");
    let Some(thread) = app.thread.take() else {
        skip("Xwayland does not start");
        return;
    };
    // Without the sender in it, the client waits for nothing more.
    drop(app);
    thread.join().expect("client");
}

/// Wait until the handler is told, first of the surface and then of its map.
/// Before that it is told of the decorations, which a window without hints has
/// too.
fn expect(hears: &Receiver<Told>, requested: [bool; 3]) {
    let told = |what, how| {
        let told = hears.recv_timeout(Duration::from_secs(10));
        assert_eq!(told, Ok((what, how)));
    };
    told(DECORATIONS, [true, true, false]);
    told("associate", requested);
    told("mapped", requested);
}

const FIRST: [&str; 4] = [
    "_NET_WM_STATE_FULLSCREEN",
    "_NET_WM_STATE_MAXIMIZED_VERT",
    "_NET_WM_STATE_MAXIMIZED_HORZ",
    "_NET_WM_STATE_SKIP_TASKBAR",
];

/// As most clients do it: all in one go, before wlroots has heard of the window.
#[test]
fn a_state_asked_for_together_with_the_window_is_told() {
    with_client(|mut client, hears| {
        let both = [client.create(), client.map_with(&FIRST)].concat();
        client.x.write_all(&both).expect("send");
        expect(&hears, [true, false, true]);
        // wlroots has written the property anew by now.
        for state in FIRST {
            assert!(client.has(state), "{state}");
        }

        // The next time, only what is asked for then.
        client.unmap();
        let again = client.map_with(&["_NET_WM_STATE_HIDDEN"]);
        client.x.write_all(&again).expect("send");
        expect(&hears, [false, true, false]);
        assert!(!client.has(FIRST[0]));

        client.unmap();
        let map = Client::request(8, 0, &[client.window]);
        client.x.write_all(&map).expect("send");
        expect(&hears, [false; 3]);
    });
}

/// By a client that takes its time.
#[test]
fn a_state_asked_for_before_the_map_is_told() {
    with_client(|mut client, hears| {
        let create = client.create();
        client.x.write_all(&create).expect("send");
        std::thread::sleep(Duration::from_millis(300));
        let map = client.map_with(&FIRST[..1]);
        client.x.write_all(&map).expect("send");
        expect(&hears, [false, false, true]);
    });
}

/// What a window says of its decorations is told before it has a surface, and
/// each time that it says it anew. One that says nothing wants all.
#[test]
fn the_decorations_a_window_wants_are_told() {
    // The second and third of these are flags and decorations: `DECORATIONS`
    // is 2, and of those all is 1, the border 2 and the title 8.
    let hints = |flags, decorations| Some([flags, 0, decorations, 0, 0]);
    with_client(move |mut client, hears| {
        let next = || hears.recv_timeout(Duration::from_secs(10)).expect("told");
        let made = [
            client.create(),
            client.motif(hints(2, 0)),
            client.map_with(&[]),
        ];
        client.x.write_all(&made.concat()).expect("send");
        assert_eq!(next(), (DECORATIONS, [false; 3]));
        assert_eq!(next().0, "associate");
        assert_eq!(next().0, "mapped");
        for (hints, title, border) in [
            (hints(2, 8), true, false),
            (hints(2, 2), false, true),
            (hints(2, 1), true, true),
            (hints(2, 0), false, false),
            (None, true, true),
        ] {
            let set = client.motif(hints);
            client.x.write_all(&set).expect("send");
            assert_eq!(next(), (DECORATIONS, [title, border, false]), "{hints:?}");
        }
    });
}
