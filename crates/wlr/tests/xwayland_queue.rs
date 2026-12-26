//! That wlroots handles X11 events which libxcb read while wlroots was not
//! looking for any, with a real Xwayland and a client that speaks X11 to it.
//!
//! The run waits for events without a limit here, as a compositor does, and the
//! X server has nothing more to say: what is missed stays missed.
//!
//! See `common::x11::skip` for where Xwayland cannot be started.
#![cfg(wlr_has_xwayland)]

mod common;

use std::io::Write;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use common::x11::{Client, skip};
use rustix::process::{Pid, Signal, getpid, kill_process, set_child_subreaper};
use wlr::{Backend, Box2D, Display, Interest, Readiness, Runtime, SourceId, Until};
use wlr::{XwaylandSurface, XwaylandSurfaceId};

/// Whether wlroots asked X about the message that has it look, to log it.
static LOGGED: AtomicBool = AtomicBool::new(false);
/// How many times an Xwayland ended and wlroots prepared for the next.
static ENDED: AtomicU32 = AtomicU32::new(0);

const LONG: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq)]
enum Told {
    /// Xwayland is there.
    Ready,
    /// Between two turns of the loop, which waits for the client to go on.
    Held,
    Mapped,
}

struct App<'r> {
    runtime: &'r Runtime,
    told: Sender<Told>,
    go_on: Receiver<()>,
    new: Option<XwaylandSurfaceId>,
    /// Do not wait for events.
    busy: bool,
    /// How many times to write to X.
    writes: u32,
    turns: Arc<AtomicU32>,
    done: bool,
}

impl wlr::OutputHandler for App<'_> {}
impl wlr::SeatHandler for App<'_> {}
impl wlr::FdHandler for App<'_> {
    fn fd_ready(&mut self, _source: SourceId, _fd: BorrowedFd<'_>, _readiness: Readiness) {
        self.done = true;
    }
}
impl wlr::ToplevelHandler for App<'_> {
    fn xwayland_ready(&mut self, _display: Option<&str>) {
        let _ = self.told.send(Told::Ready);
    }

    fn new_xwayland_surface(&mut self, surface: &XwaylandSurface<'_>) {
        // wlroots has windows of its own, which are of this kind.
        if !surface.override_redirect() {
            self.new = Some(surface.id());
        }
    }

    fn xwayland_surface_mapped(&mut self, _surface: &XwaylandSurface<'_>) {
        let _ = self.told.send(Told::Mapped);
    }
}
impl wlr::LoopHandler for App<'_> {
    fn should_stop(&mut self) -> bool {
        self.turns.fetch_add(1, Ordering::Relaxed);
        if let Some(window) = self.new.take() {
            let _ = self.told.send(Told::Held);
            let _ = self.go_on.recv_timeout(LONG);
            // This writes to X, and libxcb reads what has come while it does. The
            // window is there already, or X would have something to say to it.
            let place = Box2D::new(0, 0, 200, 200);
            for _ in 0..self.writes {
                self.runtime.configure_xwayland_surface(window, place);
            }
            if self.busy {
                // Something for the next write, which is that of the message that
                // has wlroots look. That is only for a loop that turns meanwhile:
                // another finds it, and what was missed with it.
                let _ = self.told.send(Told::Held);
                let _ = self.go_on.recv_timeout(LONG);
            }
        }
        if self.busy {
            // As long as an answer from X takes.
            std::thread::sleep(Duration::from_millis(2));
        }
        self.done
    }
}

/// What the client's thread has.
struct Side {
    display: String,
    hears: Receiver<Told>,
    go_on: Sender<()>,
    busy: bool,
    turns: Arc<AtomicU32>,
    /// Ends the run when it is closed, by a panic too.
    _end: UnixStream,
}

impl Side {
    fn expect(&self, what: Told) {
        assert_eq!(self.hears.recv_timeout(LONG), Ok(what));
    }

    /// How many turns the loop makes in half a second.
    fn turns(&self) -> u32 {
        let before = self.turns.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(500));
        self.turns.load(Ordering::Relaxed) - before
    }

    /// Have the window be mapped at a time when wlroots does not handle events,
    /// and then be written to.
    fn map_while_held(&self, client: &mut Client) {
        let create = client.create();
        client.x.write_all(&create).expect("send");
        self.expect(Told::Held);
        let map = Client::request(8, 0, &[client.window]);
        client.x.write_all(&map).expect("send");
        // The answer to a later request, so the window manager was sent the first.
        client.atom("WM_NAME");
        self.go_on.send(()).expect("held");

        if self.busy {
            self.expect(Told::Held);
            // `WM_NAME`, a `STRING` of no length.
            let name = Client::request(18, 0, &[client.window, 39, 31, 8, 0]);
            client.x.write_all(&name).expect("send");
            client.atom("WM_NAME");
            self.go_on.send(()).expect("held");
        }
        // It takes milliseconds, unless by chance.
        let told = self.hears.recv_timeout(Duration::from_secs(5));
        assert_eq!(told, Ok(Told::Mapped));
    }
}

#[derive(PartialEq)]
enum How {
    /// Xwayland starts with the compositor.
    Eager,
    /// It starts for its first client.
    Lazy,
    /// As `Eager`, and the loop never blocks.
    Busy,
    /// As `Eager`, and so much is written that the socket is full if X does not
    /// read.
    Full,
}

/// Run `client` in a thread against a compositor with Xwayland.
fn with_client(how: How, client: impl FnOnce(&Side) + Send + 'static) {
    let lazy = how == How::Lazy;
    let _serial = common::headless_guard();
    common::headless_env();
    let log = |_, line: &str| {
        if line.contains("unhandled x11 client message 0 ") {
            LOGGED.store(true, Ordering::Relaxed);
        }
        if line.contains("Restarting Xwayland (lazy)") {
            ENDED.fetch_add(1, Ordering::Relaxed);
        }
    };
    wlr::init_logging(wlr::LogLevel::Debug, Some(log));
    // wlroots starts Xwayland by way of a process that ends.
    set_child_subreaper(Some(getpid())).expect("Linux");
    let _dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_seat(&display, "seat0").expect("seat");
    if let Err(error) = runtime.create_xwayland(&display, lazy) {
        skip(&error.to_string());
        return;
    }
    let (told, hears) = channel();
    let (go_on, goes_on) = channel();
    let (end, ends) = UnixStream::pair().expect("a pair of sockets");
    runtime.add_fd(ends.into(), Interest::READABLE);
    let turns = Arc::new(AtomicU32::new(0));
    let side = Side {
        display: runtime.xwayland_display_name().expect("a display"),
        hears,
        go_on,
        busy: how == How::Busy,
        turns: Arc::clone(&turns),
        _end: end,
    };
    let thread = std::thread::spawn(move || {
        // It only starts for a client if it is lazy.
        if !lazy && side.hears.recv_timeout(LONG) == Err(RecvTimeoutError::Timeout) {
            return false;
        }
        client(&side);
        true
    });
    let mut app = App {
        runtime: &runtime,
        told,
        go_on: goes_on,
        new: None,
        busy: how == How::Busy,
        // Twice what the socket holds, so that some is left for later, and less
        // than what libxcb puts off without waiting.
        writes: if how == How::Full { 150 } else { 1 },
        turns,
        done: false,
    };
    let until = if app.busy {
        Until::Turns(u32::MAX)
    } else {
        Until::Stop
    };
    backend
        .run_all(&display, &mut app, &runtime, until)
        .expect("run_all");
    if !thread.join().expect("client") {
        skip("Xwayland does not start");
    }
}

/// And the message that sees to it does not cause another, for ever.
#[test]
fn an_event_that_was_read_by_a_flush_is_handled() {
    with_client(How::Eager, |side| {
        let mut client = Client::connect(&side.display);
        side.map_while_held(&mut client);

        std::thread::sleep(Duration::from_millis(500));
        let turns = side.turns();
        assert!(turns <= 2, "{turns} turns with nothing to do");
        assert!(!LOGGED.load(Ordering::Relaxed), "wlroots is not bothered");
    });
}

/// Where the answer to one message comes in while the next is written.
#[test]
fn an_event_is_handled_though_the_loop_does_not_wait_for_any() {
    with_client(How::Busy, |side| {
        let mut client = Client::connect(&side.display);
        side.map_while_held(&mut client);
    });
}

/// The Xwayland of this test, which does nothing until this is dropped.
struct Stopped(Pid);

impl Stopped {
    /// It is a child of this process, as that is where those go whose parent
    /// ended. See `with_client`.
    fn xwayland(display: &str) -> Self {
        let own = getpid().as_raw_nonzero().to_string();
        let processes = std::fs::read_dir("/proc").expect("/proc");
        let mut children = processes.flatten().filter_map(|process| {
            let stat = std::fs::read_to_string(process.path().join("stat")).ok()?;
            // The name is in parentheses, and then come the state and the parent.
            let (_, tail) = stat.rsplit_once(')')?;
            let ours = tail.split_whitespace().nth(1)? == own;
            let line = std::fs::read(process.path().join("cmdline")).ok()?;
            // That of the last test may not have ended yet.
            let same = line.split(|byte| *byte == 0).nth(1)? == display.as_bytes();
            let id = process.file_name().to_str()?.parse().ok()?;
            Pid::from_raw(id).filter(|_| ours && same)
        });
        let child = children.next().expect("Xwayland is a child");
        assert_eq!(children.next(), None, "there is one");
        kill_process(child, Signal::STOP).expect("it is ours");
        Self(child)
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = kill_process(self.0, Signal::CONT);
    }
}

/// While X reads nothing from the window manager, the compositor goes on.
#[test]
fn an_x_server_that_does_not_read_holds_nothing_up() {
    with_client(How::Full, |side| {
        let mut client = Client::connect(&side.display);
        let create = client.create();
        client.x.write_all(&create).expect("send");
        side.expect(Told::Held);
        let map = Client::request(8, 0, &[client.window]);
        client.x.write_all(&map).expect("send");
        client.atom("WM_NAME");
        let stopped = Stopped::xwayland(&side.display);
        side.go_on.send(()).expect("held");

        std::thread::sleep(Duration::from_millis(500));
        let turns = side.turns();
        assert!(turns >= 5, "{turns} turns: it waits for X");
        assert!(turns <= 100, "{turns} turns: it spins");
        assert!(side.hears.try_recv().is_err(), "X did read");

        drop(stopped);
        let told = side.hears.recv_timeout(Duration::from_secs(5));
        assert_eq!(told, Ok(Told::Mapped));
        std::thread::sleep(Duration::from_millis(500));
        let turns = side.turns();
        assert!(turns <= 2, "{turns} turns with nothing to do");
    });
}

/// Whether the Xwayland of `display` was told how long to stay without clients.
/// wlroots cannot tell one that is too old, which ends at once then.
fn waits_for_clients(display: &str) -> bool {
    let processes = std::fs::read_dir("/proc").expect("/proc");
    processes.flatten().any(|process| {
        let line = std::fs::read(process.path().join("cmdline")).unwrap_or_default();
        let line = String::from_utf8_lossy(&line);
        let words: Vec<_> = line.split('\0').collect();
        let delay = words.iter().position(|word| *word == "-terminate");
        words.get(1) == Some(&display)
            && delay.is_some_and(|at| words[at + 1].parse::<u32>().is_ok())
    })
}

/// An Xwayland that starts on demand ends when it had no client for 10 seconds,
/// and the next one is looked after just the same.
#[test]
fn an_xwayland_without_clients_ends_and_starts_again() {
    with_client(How::Lazy, |side| {
        for ended in 1..=2 {
            let mut client = Client::connect(&side.display);
            side.expect(Told::Ready);
            side.map_while_held(&mut client);
            if !waits_for_clients(&side.display) {
                skip("this wlroots knows no Xwayland that waits for clients");
                return;
            }
            drop(client);
            let limit = Instant::now() + Duration::from_secs(60);
            while ENDED.load(Ordering::Relaxed) < ended {
                assert!(Instant::now() < limit, "it is still there");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    });
}
