//! That a run under [`Until::Stop`] never waits with something left to tell the
//! handler or a client. Nothing here wakes the loop but what the test does: there
//! is no output on, and the clients are bare sockets that send no more than they
//! are told to. [`Until::Turns`] does not wait, and so would show none of it.

mod common;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use wlr::{Backend, Display, Runtime, ToplevelId, Until};

/// One request as it goes over the wire.
fn wire(object: u32, opcode: u32, args: &[u32]) -> Vec<u32> {
    let size = 8 + 4 * u32::try_from(args.len()).expect("small");
    [&[object, size << 16 | opcode], args].concat()
}

struct Client(UnixStream);

const REGISTRY: u32 = 2;

impl Client {
    fn send(&mut self, messages: &[Vec<u32>]) {
        let bytes: Vec<u8> = messages
            .concat()
            .iter()
            .flat_map(|word| word.to_ne_bytes())
            .collect();
        self.0.write_all(&bytes).expect("send");
    }

    /// The request to bind each of `interfaces`, version 1, as the ids from 3.
    fn bind(&mut self, interfaces: &[&str]) -> Vec<Vec<u32>> {
        let mut bytes = vec![0; 1 << 16];
        self.0.set_nonblocking(true).expect("nonblocking");
        let len = self.0.read(&mut bytes).expect("the globals");
        let words: Vec<u32> = bytes[..len]
            .chunks(4)
            .map(|w| u32::from_ne_bytes(w.try_into().expect("whole words")))
            .collect();
        let find = |interface: &str| {
            let mut at = 0;
            while at < words.len() {
                let next = at + (words[at + 1] >> 18) as usize;
                // The name, the interface with its length, and the version.
                let args = &words[at + 2..next];
                let name: Vec<u8> = args[2..args.len() - 1]
                    .iter()
                    .flat_map(|w| w.to_ne_bytes())
                    .take(args[1] as usize - 1)
                    .collect();
                if name == interface.as_bytes() {
                    return args[..args.len() - 1].to_vec();
                }
                at = next;
            }
            panic!("no {interface}");
        };
        (3..)
            .zip(interfaces)
            .map(|(id, interface)| {
                let args = [find(interface), vec![1, id]].concat();
                wire(REGISTRY, 0, &args)
            })
            .collect()
    }
}

struct App {
    runtime: Runtime,
    /// Cut this client off, and have something to send to it, once it has asked
    /// for what is below.
    doomed: Option<Client>,
    toplevel: Option<ToplevelId>,
    /// Plug in another output.
    plug_in: bool,
    outputs: usize,
    until: fn(&App) -> bool,
    gone: bool,
    told: Vec<(&'static str, bool)>,
    late: bool,
}

impl wlr::OutputHandler for App {
    /// Leaves it off.
    fn new_output(&mut self, _: &wlr::Output<'_>) {
        self.outputs += 1;
    }
}
impl wlr::ToplevelHandler for App {
    fn new_toplevel(&mut self, toplevel: &wlr::Toplevel<'_>) {
        self.toplevel = Some(toplevel.id());
    }

    fn toplevel_destroyed(&mut self, _: ToplevelId) {
        self.gone = true;
    }
}
impl wlr::SeatHandler for App {
    fn session_lock_changed(&mut self, locked: bool) {
        self.told.push(("locked", locked));
    }

    fn session_lock_presented(&mut self, presented: bool) {
        self.told.push(("presented", presented));
    }
}
impl wlr::FdHandler for App {
    fn fd_ready(&mut self, _: wlr::SourceId, _: std::os::fd::BorrowedFd<'_>, _: wlr::Readiness) {
        self.late = true;
    }
}
impl wlr::LoopHandler for App {
    fn should_stop(&mut self) -> bool {
        if let Some(toplevel) = self.toplevel.take() {
            drop(self.doomed.take());
            self.runtime.close_toplevel(toplevel).expect("live");
        }
        if std::mem::take(&mut self.plug_in) {
            let output = self.runtime.rt_debug_known_outputs()[0];
            // SAFETY: the output is live, and its backend is a headless one.
            unsafe { wlr_sys::wlr_headless_add_output((*output).backend, 640, 480) };
        }
        self.late || (self.until)(self)
    }
}

struct Server<'d> {
    display: &'d Display,
    backend: &'d Backend<'d>,
    app: App,
}

impl Server<'_> {
    fn run(&mut self, until: Until) {
        let runtime = self.app.runtime.clone();
        self.backend
            .run_all(self.display, &mut self.app, &runtime, until)
            .expect("run_all");
    }

    /// Run until `until`, for up to a second.
    fn run_until(&mut self, until: fn(&App) -> bool) {
        let (cue, mut end) = UnixStream::pair().expect("socket pair");
        let runtime = self.app.runtime.clone();
        let source = runtime.add_fd(cue.into(), wlr::Interest::READABLE);
        let alarm = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            // The run may be over.
            let _ = end.write_all(&[0]);
        });
        self.app.until = until;
        self.run(Until::Stop);
        self.app.until = |_| false;
        assert!(!self.app.late, "it was the alarm that woke the loop");
        runtime.remove_fd(source).expect("still there");
        alarm.join().expect("alarm");
    }

    fn between_runs(&self) {
        for _ in 0..2 {
            self.display.event_loop().dispatch(0).expect("dispatch");
        }
    }
}

fn with_server(test: impl FnOnce(Server<'_>, Client)) {
    let _serial = common::headless_guard();
    common::headless_env();
    let dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_seat(&display, "seat0").expect("seat");
    runtime.create_xdg_shell(&display, 3).expect("xdg shell");
    runtime
        .create_session_lock_manager(&display)
        .expect("session lock");
    let socket = display.add_socket_auto().expect("socket");
    let mut client = Client(UnixStream::connect(dir.join(socket)).expect("connect"));
    client.send(&[wire(1, 1, &[REGISTRY])]);
    let mut server = Server {
        display: &display,
        backend: &backend,
        app: App {
            runtime,
            doomed: None,
            toplevel: None,
            plug_in: false,
            outputs: 0,
            until: |_| false,
            gone: false,
            told: Vec::new(),
            late: false,
        },
    };
    server.run(Until::Turns(5));
    test(server, client);
}

/// Sending what `should_stop` caused finds the client dead, and so calls a
/// handler after which `should_stop` has another answer.
#[test]
fn a_client_found_dead_after_should_stop_is_told_of_at_once() {
    with_server(|mut server, mut client| {
        let mut requests = client.bind(&["wl_compositor", "xdg_wm_base"]);
        // A surface, 5, an xdg surface, 6, and a toplevel, 7.
        requests.extend([wire(3, 0, &[5]), wire(4, 2, &[6, 5]), wire(6, 1, &[7])]);
        client.send(&requests);
        server.app.doomed = Some(client);
        server.run_until(|app| app.gone);
    });
}

/// An event that `should_stop` causes itself comes after it.
#[test]
fn should_stop_is_asked_again_after_an_event_that_it_caused() {
    with_server(|mut server, _client| {
        assert_eq!(server.app.outputs, 1);
        server.app.plug_in = true;
        server.run_until(|app| app.outputs == 2);
    });
}

/// With no output on, a lock is on every screen from the start, and there may
/// never be another event.
#[test]
fn a_lock_or_an_unlock_between_runs_is_told_at_once() {
    with_server(|mut server, mut client| {
        let mut requests = client.bind(&["ext_session_lock_manager_v1"]);
        requests.push(wire(3, 1, &[4]));
        client.send(&requests);
        server.between_runs();
        assert!(server.app.runtime.session_lock_is_presented());
        server.run_until(|app| app.told == [("locked", true), ("presented", true)]);

        client.send(&[wire(4, 2, &[])]);
        server.between_runs();
        assert!(!server.app.runtime.is_session_locked());
        server.app.told.clear();
        server.run_until(|app| app.told == [("locked", false), ("presented", false)]);
    });
}
