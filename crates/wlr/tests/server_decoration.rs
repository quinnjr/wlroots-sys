//! Who draws a window's title bar, by the KDE protocol and by xdg-decoration,
//! and the request to be minimized: what the compositor is told, and when, with
//! a real client that waits for the server after each step.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use common::client::ClientThread;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_compositor, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_plasma::server_decoration::client::{
    org_kde_kwin_server_decoration as kde, org_kde_kwin_server_decoration_manager as kde_manager,
};
use wlr::{
    Backend, DecorationMode, Display, Runtime, ServerDecorationMode, Toplevel, ToplevelId, Until,
};

/// The protocol's numbers.
const NONE: u32 = 0;
const CLIENT: u32 = 1;
const SERVER: u32 = 2;

const NEXT: &str = "the next run";

#[derive(Default)]
struct State {
    /// What the server said by the KDE protocol, by the object and the mode.
    /// The manager is object 0.
    kde: Vec<(u32, u32)>,
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(State: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(State: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(State: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        _: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
        }
    }
}

impl Dispatch<kde_manager::OrgKdeKwinServerDecorationManager, ()> for State {
    fn event(
        state: &mut Self,
        _: &kde_manager::OrgKdeKwinServerDecorationManager,
        event: kde_manager::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let kde_manager::Event::DefaultMode { mode } = event {
            state.kde.push((0, mode));
        }
    }
}

impl Dispatch<kde::OrgKdeKwinServerDecoration, ()> for State {
    fn event(
        state: &mut Self,
        object: &kde::OrgKdeKwinServerDecoration,
        event: kde::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let kde::Event::Mode { mode } = event {
            state.kde.push((object.id().protocol_id(), mode));
        }
    }
}

struct Client {
    globals: GlobalList,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    compositor: wl_compositor::WlCompositor,
    wm_base: xdg_wm_base::XdgWmBase,
    hears: Receiver<String>,
}

struct Window {
    surface: wl_surface::WlSurface,
    xdg_surface: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
}

impl Client {
    fn new(stream: std::os::unix::net::UnixStream, hears: Receiver<String>) -> Self {
        let conn = Connection::from_socket(stream).expect("connect");
        let (globals, queue) = registry_queue_init::<State>(&conn).expect("registry");
        let qh = queue.handle();
        Self {
            compositor: globals.bind(&qh, 1..=6, ()).expect("wl_compositor"),
            wm_base: globals.bind(&qh, 1..=6, ()).expect("xdg_wm_base"),
            globals,
            queue,
            qh,
            state: State::default(),
            hears,
        }
    }

    fn surface(&self) -> wl_surface::WlSurface {
        self.compositor.create_surface(&self.qh, ())
    }

    fn window(&self, surface: wl_surface::WlSurface) -> Window {
        let xdg_surface = self.wm_base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg_surface.get_toplevel(&self.qh, ());
        Window {
            surface,
            xdg_surface,
            toplevel,
        }
    }

    fn kde(&self) -> kde_manager::OrgKdeKwinServerDecorationManager {
        let bound = self.globals.bind(&self.qh, 1..=1, ());
        bound.expect("the KDE manager")
    }

    fn xdg(&self) -> zxdg_decoration_manager_v1::ZxdgDecorationManagerV1 {
        let bound = self.globals.bind(&self.qh, 1..=1, ());
        bound.expect("the xdg-decoration manager")
    }

    /// What the compositor is told of what was asked for up to here.
    fn told(&mut self) -> Vec<String> {
        self.queue.roundtrip(&mut self.state).expect("roundtrip");
        self.hears.try_iter().collect()
    }
}

struct App {
    runtime: Runtime,
    told: Sender<String>,
    client: Option<ClientThread<()>>,
    /// The first toplevel is the one all of this is about.
    id: Option<ToplevelId>,
    /// Set for this run to end, while the client goes on.
    ends: Arc<AtomicBool>,
}

impl App {
    fn tell(&self, id: ToplevelId, what: String) {
        assert_eq!(Some(id), self.id, "{what}");
        // The client may be done.
        let _ = self.told.send(what);
    }
}

impl wlr::OutputHandler for App {}
impl wlr::SeatHandler for App {}
impl wlr::FdHandler for App {}
impl wlr::ToplevelHandler for App {
    fn new_toplevel(&mut self, toplevel: &Toplevel<'_>) {
        self.id = Some(toplevel.id());
        self.tell(toplevel.id(), "new".into());
    }

    fn initial_commit(&mut self, toplevel: &Toplevel<'_>) {
        let is_minimized = toplevel.requested().minimized;
        self.tell(toplevel.id(), format!("commit, minimized {is_minimized}"));
    }

    fn toplevel_destroyed(&mut self, id: ToplevelId) {
        assert_eq!(self.runtime.server_decoration_mode(id), None);
        self.tell(id, "gone".into());
    }

    fn request_minimize(&mut self, id: ToplevelId) {
        self.tell(id, "minimize".into());
    }

    fn decoration_created(&mut self, id: ToplevelId) {
        self.tell(id, "xdg made".into());
        // It can be answered from here on.
        let mode = DecorationMode::ServerSide;
        assert_eq!(self.runtime.set_decoration_mode(id, mode), Some(()));
    }

    fn request_decoration_mode(&mut self, id: ToplevelId, preference: Option<DecorationMode>) {
        self.tell(id, format!("xdg {preference:?}"));
    }

    fn decoration_destroyed(&mut self, id: ToplevelId) {
        self.tell(id, "xdg gone".into());
        let mode = DecorationMode::ServerSide;
        assert_eq!(self.runtime.set_decoration_mode(id, mode), None);
    }

    fn server_decoration_changed(&mut self, id: ToplevelId, mode: Option<ServerDecorationMode>) {
        assert_eq!(self.runtime.server_decoration_mode(id), mode);
        self.tell(id, format!("kde {mode:?}"));
    }
}
impl wlr::LoopHandler for App {
    fn should_stop(&mut self) -> bool {
        let is_done = self.client.as_ref().is_some_and(ClientThread::is_finished);
        is_done || self.ends.swap(false, Ordering::SeqCst)
    }
}

/// Run `script` as a client of a compositor that offers both protocols.
fn with_client(script: impl FnOnce(&mut Client) + Send + 'static) {
    with_client_in_runs(1, move |client, _| script(client));
}

/// The compositor runs that often. `script` ends a run but the last by the
/// flag, and hears `NEXT` once that is over.
fn with_client_in_runs(
    runs: usize,
    script: impl FnOnce(&mut Client, &AtomicBool) + Send + 'static,
) {
    let _serial = common::headless_guard();
    common::headless_env();
    let dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_xdg_shell(&display, 6).expect("shell");
    let made = runtime.create_xdg_decoration_manager(&display);
    made.expect("xdg-decoration");
    let server = ServerDecorationMode::ServerSide;
    let made = runtime.create_server_decoration_manager(&display, server);
    made.expect("the KDE protocol");
    let again = runtime.create_server_decoration_manager(&display, server);
    assert!(matches!(again, Err(wlr::Error::Operation(_))), "{again:?}");

    let path = dir.join(display.add_socket_auto().expect("socket"));
    let stream = common::connect_socket(&path);
    let (told, hears) = channel();
    let ends = Arc::new(AtomicBool::new(false));
    let ended = ends.clone();
    let client = ClientThread::spawn(&path, move || {
        script(&mut Client::new(stream, hears), &ended);
    });
    let mut app = App {
        runtime: runtime.clone(),
        told,
        client: Some(client),
        id: None,
        ends,
    };
    for run in 0..runs {
        if run > 0 {
            app.id = None;
            let _ = app.told.send(NEXT.into());
        }
        backend
            .run_all(&display, &mut app, &runtime, Until::Stop)
            .expect("run_all");
    }
    app.client.take().expect("a client").join().expect("client");
}

/// As GTK does it: the object is there before the toplevel. The handler is told
/// of what holds, whoever decided it, and only when it changes.
#[test]
fn the_kde_mode_is_told_by_toplevel() {
    with_client(|client| {
        let manager = client.kde();
        let surface = client.surface();
        let object = manager.create(&surface, &client.qh, ());
        let number = object.id().protocol_id();
        assert_eq!(client.told(), [""; 0], "it may be no window at all");
        assert_eq!(client.state.kde, [(0, SERVER), (number, SERVER)]);

        let window = client.window(surface);
        assert_eq!(client.told(), ["new", "kde Some(ServerSide)"]);
        object.request_mode(CLIENT);
        assert_eq!(client.told(), ["kde Some(ClientSide)"]);
        object.request_mode(CLIENT);
        assert_eq!(client.told(), [""; 0], "the same");
        object.request_mode(NONE);
        object.request_mode(SERVER);
        let told = ["kde Some(Undecorated)", "kde Some(ServerSide)"];
        assert_eq!(client.told(), told);
        // wlroots takes what the protocol does not have.
        object.request_mode(7);
        assert_eq!(client.told(), ["kde Some(Undecorated)"]);
        object.release();
        assert_eq!(client.told(), ["kde None"]);
        // The client is told the same as the compositor.
        let modes: Vec<u32> = client.state.kde[2..].iter().map(|it| it.1).collect();
        assert_eq!(modes, [CLIENT, NONE, SERVER, 7]);

        // One that is made for a window that is there.
        window.surface.commit();
        assert_eq!(client.told(), ["commit, minimized false"]);
        let _object = manager.create(&window.surface, &client.qh, ());
        assert_eq!(client.told(), ["kde Some(ServerSide)"]);
    });
}

/// The object that was made last counts, and what the others say does not.
#[test]
fn the_newest_kde_object_of_a_surface_counts() {
    with_client(|client| {
        let manager = client.kde();
        let window = client.window(client.surface());
        let first = manager.create(&window.surface, &client.qh, ());
        first.request_mode(CLIENT);
        let second = manager.create(&window.surface, &client.qh, ());
        let third = manager.create(&window.surface, &client.qh, ());
        let told = [
            "new",
            "kde Some(ServerSide)",
            "kde Some(ClientSide)",
            "kde Some(ServerSide)",
            "kde Some(ServerSide)",
        ];
        assert_eq!(client.told(), told);
        first.request_mode(NONE);
        second.release();
        assert_eq!(client.told(), [""; 0]);
        third.release();
        assert_eq!(client.told(), ["kde Some(Undecorated)"]);
        // What another surface has is none of this one's.
        let other = client.surface();
        let others = manager.create(&other, &client.qh, ());
        others.request_mode(CLIENT);
        assert_eq!(client.told(), [""; 0]);
        first.request_mode(SERVER);
        assert_eq!(client.told(), ["kde Some(ServerSide)"]);
        first.release();
        assert_eq!(client.told(), ["kde None"]);
    });
}

/// The toplevel may go before the object, and the surface before that is
/// released, on which wlroots frees it. wlroots aborts if it is still listened
/// to then.
#[test]
fn a_kde_object_outlives_its_toplevel() {
    with_client(|client| {
        let manager = client.kde();
        let window = client.window(client.surface());
        let object = manager.create(&window.surface, &client.qh, ());
        assert_eq!(client.told(), ["new", "kde Some(ServerSide)"]);
        window.toplevel.destroy();
        window.xdg_surface.destroy();
        assert_eq!(client.told(), ["gone"]);
        object.request_mode(CLIENT);
        assert_eq!(client.told(), [""; 0]);
        window.surface.destroy();
        assert_eq!(client.told(), [""; 0]);
        // On an object without a surface.
        object.request_mode(SERVER);
        object.release();
        assert_eq!(client.told(), [""; 0]);
    });
}

/// The object is told of before the first commit, a client that states nothing
/// is not taken for one without it, and its end is told.
#[test]
fn the_xdg_decoration_object_is_told_of() {
    with_client(|client| {
        let manager = client.xdg();
        let window = client.window(client.surface());
        let object = manager.get_toplevel_decoration(&window.toplevel, &client.qh, ());
        assert_eq!(client.told(), ["new", "xdg made"]);
        window.surface.commit();
        assert_eq!(client.told(), ["commit, minimized false"], "it is answered");
        object.set_mode(zxdg_toplevel_decoration_v1::Mode::ClientSide);
        object.unset_mode();
        assert_eq!(client.told(), ["xdg Some(ClientSide)", "xdg None"]);
        object.destroy();
        assert_eq!(client.told(), ["xdg gone"]);
        // After the first commit it is told of too, and once.
        let again = manager.get_toplevel_decoration(&window.toplevel, &client.qh, ());
        assert_eq!(client.told(), ["xdg made"]);
        again.destroy();
        window.toplevel.destroy();
        assert_eq!(client.told(), ["xdg gone", "gone"]);
    });
}

/// It is an error to destroy the toplevel first. Then that is all that is told.
#[test]
fn an_xdg_decoration_object_goes_with_its_toplevel() {
    with_client(|client| {
        let window = client.window(client.surface());
        let manager = client.xdg();
        let _object = manager.get_toplevel_decoration(&window.toplevel, &client.qh, ());
        assert_eq!(client.told(), ["new", "xdg made"]);
        window.toplevel.destroy();
        let end = client.queue.roundtrip(&mut client.state);
        assert!(end.is_err(), "orphaned");
        let told: Vec<String> = client.hears.try_iter().collect();
        assert_eq!(told, ["gone"]);
    });
}

/// Neither has the other one keep quiet.
#[test]
fn a_window_with_both_objects_is_told_of_by_both() {
    with_client(|client| {
        let window = client.window(client.surface());
        let xdg = client.xdg();
        let xdg = xdg.get_toplevel_decoration(&window.toplevel, &client.qh, ());
        let kde = client.kde().create(&window.surface, &client.qh, ());
        let told = ["new", "xdg made", "kde Some(ServerSide)"];
        assert_eq!(client.told(), told);
        kde.request_mode(CLIENT);
        xdg.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        let told = ["kde Some(ClientSide)", "xdg Some(ServerSide)"];
        assert_eq!(client.told(), told);
        xdg.destroy();
        assert_eq!(client.told(), ["xdg gone"]);
        kde.release();
        assert_eq!(client.told(), ["kde None"]);
    });
}

/// Before the first commit as well as after, and each time.
#[test]
fn the_request_to_be_minimized_is_told() {
    with_client(|client| {
        let window = client.window(client.surface());
        window.toplevel.set_minimized();
        window.surface.commit();
        let told = ["new", "minimize", "commit, minimized true"];
        assert_eq!(client.told(), told);
        window.toplevel.set_minimized();
        window.toplevel.set_minimized();
        assert_eq!(client.told(), ["minimize", "minimize"]);
    });
}

/// A toplevel that was announced to an earlier run is unknown to this one,
/// which is told nothing of what its client does with it.
#[test]
fn a_toplevel_of_an_earlier_run_is_not_told_of() {
    with_client_in_runs(2, |client, ends| {
        let window = client.window(client.surface());
        assert_eq!(client.told(), ["new"]);
        ends.store(true, Ordering::SeqCst);
        // It looks once it has something to do.
        client.surface();
        client.queue.flush().expect("flush");
        let next = client.hears.recv_timeout(Duration::from_secs(20));
        assert_eq!(next.as_deref(), Ok(NEXT));

        let kde = client.kde().create(&window.surface, &client.qh, ());
        kde.request_mode(CLIENT);
        let xdg = client.xdg();
        let xdg = xdg.get_toplevel_decoration(&window.toplevel, &client.qh, ());
        assert_eq!(client.told(), [""; 0]);
        xdg.destroy();
        kde.release();
        assert_eq!(client.told(), [""; 0]);
    });
}

/// A client may make as many objects as it likes, and does not hold up all
/// others with that at its end. Were each searched for, this would take many
/// seconds, and it takes a few hundredths of one.
#[test]
fn many_kde_objects_of_one_surface_are_no_burden() {
    with_client(|client| {
        let manager = client.kde();
        let window = client.window(client.surface());
        assert_eq!(client.told(), ["new"]);
        for _ in 0..50 {
            for _ in 0..1000 {
                manager.create(&window.surface, &client.qh, ());
            }
            assert_eq!(client.told().len(), 1000);
        }
        window.toplevel.destroy();
        window.xdg_surface.destroy();
        window.surface.destroy();
        let begun = Instant::now();
        assert_eq!(client.told(), ["gone"]);
        let took = begun.elapsed();
        assert!(took < Duration::from_secs(4), "it took {took:?}");
    });
}
