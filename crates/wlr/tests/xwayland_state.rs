//! That the state an X11 client asks for before its window is mapped is told
//! and kept, with a real Xwayland and a client that speaks X11 to it.
//!
//! Where Xwayland cannot be started this tests nothing, and says so, whether or
//! not the output of tests is captured. It fails instead on CI if Xwayland is
//! installed there, and anywhere with `WLR_REQUIRE_XWAYLAND=1`.
#![cfg(wlr_has_xwayland)]

mod common;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use wlr::{Backend, Display, Runtime, Until, XwaylandSurface};

/// What the handler was told of, and which of maximized, minimized and
/// fullscreen the window asked for then.
type Told = (&'static str, [bool; 3]);

fn requested(surface: &XwaylandSurface<'_>) -> [bool; 3] {
    let state = surface.requested();
    [state.maximized, state.minimized, state.fullscreen]
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

/// An X11 client with one window.
struct Client {
    x: UnixStream,
    root: u32,
    window: u32,
}

/// `XCB_ATOM_ATOM`.
const ATOM: u32 = 4;

impl Client {
    fn connect(display: &str) -> Self {
        let number = display.trim_start_matches(':');
        let mut x = UnixStream::connect(format!("/tmp/.X11-unix/X{number}")).expect("connect");
        x.write_all(&[b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            .expect("send");
        let mut head = [0; 8];
        x.read_exact(&mut head).expect("setup");
        assert_eq!(head[0], 1, "refused");
        let mut setup = vec![0; usize::from(u16::from_le_bytes([head[6], head[7]])) * 4];
        x.read_exact(&mut setup).expect("setup");
        let vendor = usize::from(u16::from_le_bytes([setup[16], setup[17]]));
        let screen = 32 + vendor.next_multiple_of(4) + usize::from(setup[21]) * 8;
        Self {
            root: word(&setup, screen),
            window: word(&setup, 4) + 1,
            x,
        }
    }

    /// A request of this many words after the first.
    fn request(opcode: u8, detail: u8, words: &[u32]) -> Vec<u8> {
        let len = u16::try_from(words.len() + 1).expect("short");
        let mut bytes = vec![opcode, detail];
        bytes.extend(len.to_le_bytes());
        bytes.extend(words.iter().flat_map(|word| word.to_le_bytes()));
        bytes
    }

    /// Send a request, and return the reply to it.
    fn ask(&mut self, request: &[u8]) -> Vec<u8> {
        self.x.write_all(request).expect("send");
        let mut reply = vec![0; 32];
        self.x.read_exact(&mut reply).expect("reply");
        assert_eq!(reply[0], 1, "an error or an event: {reply:?}");
        let mut rest = vec![0; word(&reply, 4) as usize * 4];
        self.x.read_exact(&mut rest).expect("reply");
        reply.extend(rest);
        reply
    }

    fn atom(&mut self, name: &str) -> u32 {
        let mut padded = name.as_bytes().to_vec();
        padded.resize(name.len().next_multiple_of(4), 0);
        let mut words = vec![u32::try_from(name.len()).expect("short")];
        words.extend(padded.chunks(4).map(|four| word(four, 0)));
        word(&self.ask(&Self::request(16, 0, &words)), 8)
    }

    fn create(&self) -> Vec<u8> {
        // 200 by 200, without a border, and with a background.
        let place = [0, 200 | 200 << 16, 1 << 16];
        let words = [&[self.window, self.root], &place[..], &[0, 2, 0xff_ffff]].concat();
        Self::request(1, 0, &words)
    }

    /// Ask for `states`, and for the window to be mapped.
    fn map_with(&mut self, states: &[&str]) -> Vec<u8> {
        let property = self.atom("_NET_WM_STATE");
        let states: Vec<u32> = states.iter().map(|state| self.atom(state)).collect();
        let count = u32::try_from(states.len()).expect("few");
        let head = [self.window, property, ATOM, 32, count];
        let mut bytes = Self::request(18, 0, &[&head[..], &states].concat());
        bytes.extend(Self::request(8, 0, &[self.window]));
        bytes
    }

    /// Unmap the window, and leave time for wlroots to delete the property on
    /// that, as a client has to.
    fn unmap(&mut self) {
        let unmap = Self::request(10, 0, &[self.window]);
        self.x.write_all(&unmap).expect("send");
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Whether the window's property has `state`.
    fn has(&mut self, state: &str) -> bool {
        let (property, state) = (self.atom("_NET_WM_STATE"), self.atom(state));
        let reply = self.ask(&Self::request(20, 0, &[self.window, property, ATOM, 0, 64]));
        let count = word(&reply, 16) as usize;
        (0..count).any(|n| word(&reply, 32 + n * 4) == state)
    }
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

/// Whether there is an Xwayland to start.
fn is_installed() -> bool {
    let named = std::env::var_os("WLR_XWAYLAND").map(std::path::PathBuf::from);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path).map(|dir| dir.join("Xwayland"));
    let usual = std::path::PathBuf::from("/usr/bin/Xwayland");
    named
        .into_iter()
        .chain(found)
        .chain([usual])
        .any(|file| file.is_file())
}

/// Have the test pass without a result, if that is all right here.
fn skip(why: &str) {
    let is_set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let installed = is_installed();
    assert!(
        !is_set("WLR_REQUIRE_XWAYLAND") && !(is_set("CI") && installed),
        "nothing was tested: {why} (Xwayland installed: {installed})"
    );
    // Not by `eprintln!`, which is only shown for a test that fails.
    let note = format!("\nSKIPPED, nothing was tested: {why} (Xwayland installed: {installed})\n");
    std::io::stderr().write_all(note.as_bytes()).expect("write");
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
fn expect(hears: &Receiver<Told>, requested: [bool; 3]) {
    for what in ["associate", "mapped"] {
        let told = hears.recv_timeout(Duration::from_secs(10));
        assert_eq!(told, Ok((what, requested)));
    }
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
