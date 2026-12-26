//! Which globals a client sees, and may bind, with [`wlr::Runtime::set_global_filter`].

mod common;

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::client::ClientThread;
use wayland_client::globals::{Global, GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1, wp_security_context_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1;
use wlr::{Backend, Display, GlobalRequest, Runtime};

const LAYER_SHELL: &str = "zwlr_layer_shell_v1";
const LATE: &str = "zwlr_virtual_pointer_manager_v1";
const LATE_FOR_ALL: &str = "zwp_virtual_keyboard_manager_v1";

struct Log;

struct Client {
    globals: GlobalList,
    queue: EventQueue<Log>,
}

impl Client {
    fn connect(path: &Path) -> Self {
        let stream = common::connect_socket(path);
        let connection = Connection::from_socket(stream).expect("connection");
        let (globals, queue) = registry_queue_init::<Log>(&connection).expect("globals");
        Self { globals, queue }
    }

    fn global(&self, interface: &str) -> Option<Global> {
        let all = self.globals.contents().clone_list();
        all.into_iter().find(|it| it.interface == interface)
    }

    fn sees(&self, interface: &str) -> bool {
        self.global(interface).is_some()
    }

    fn sync(&mut self) {
        self.queue.roundtrip(&mut Log).expect("roundtrip");
    }

    /// Bind a name as the layer shell, and tell what the server says to that.
    fn guess(mut self, name: u32) -> String {
        let qh = self.queue.handle();
        let registry = self.globals.registry();
        let _: zwlr_layer_shell_v1::ZwlrLayerShellV1 = registry.bind(name, 1, &qh, ());
        let error = self.queue.roundtrip(&mut Log).expect_err("a refusal");
        error.to_string().replace(&name.to_string(), "N")
    }
}

/// Run a client, which may ask for a call of `late` by setting what it is given.
fn serve(
    display: &Display,
    path: &Path,
    client: impl FnOnce(&Path, &AtomicBool) + Send + 'static,
    late: impl FnOnce(),
) {
    let wants = Arc::new(AtomicBool::new(false));
    let mut late = Some(late);
    let thread = {
        let (path, wants) = (path.to_owned(), wants.clone());
        ClientThread::spawn(&path.clone(), move || client(&path, &wants))
    };
    while !thread.is_finished() {
        display.event_loop().dispatch(5).expect("dispatch");
        if wants.swap(false, Ordering::SeqCst)
            && let Some(late) = late.take()
        {
            late();
        }
        display.flush_clients();
    }
    thread.join().expect("client");
}

/// Have clients that connect to `path` be of this app in a sandbox. That ends with
/// what is returned.
fn sandbox(client: &mut Client, path: &Path, app: &str) -> UnixStream {
    let qh = client.queue.handle();
    let manager: wp_security_context_manager_v1::WpSecurityContextManagerV1 =
        client.globals.bind(&qh, 1..=1, ()).expect("contexts");
    let _ = std::fs::remove_file(path);
    let listener: OwnedFd = UnixListener::bind(path).expect("a socket").into();
    let (open, close) = UnixStream::pair().expect("a pair of sockets");
    let context = manager.create_listener(listener.as_fd(), close.as_fd(), &qh, ());
    context.set_sandbox_engine("org.wlr.test".into());
    context.set_app_id(app.into());
    context.set_instance_id("one".into());
    context.commit();
    client.sync();
    open
}

#[test]
fn a_client_neither_sees_nor_binds_what_is_not_for_it() {
    let _serial = common::headless_guard();
    common::headless_env();
    let dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime
        .create_security_context_manager(&display)
        .expect("contexts");
    let filter = |request: &GlobalRequest<'_>| {
        assert_eq!(request.pid(), Some(std::process::id()));
        // SAFETY: these always succeed.
        let ids = unsafe { (getuid(), getgid()) };
        assert_eq!((request.uid(), request.gid()), ids);
        let Some(context) = request.security_context() else {
            return true;
        };
        assert_eq!(context.sandbox_engine().as_deref(), Some("org.wlr.test"));
        assert_eq!(context.instance_id().as_deref(), Some("one"));
        match context.app_id().as_deref() {
            Some("app") => ![LAYER_SHELL, LATE].contains(&request.interface()),
            _ => panic!("another app"),
        }
    };
    runtime.set_global_filter(&display, filter).expect("filter");
    assert!(runtime.set_global_filter(&display, |_| true).is_err());
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime
        .create_layer_shell(&display, 4)
        .expect("layer-shell");
    runtime.create_seat(&display, "seat0").expect("seat");
    let path = dir.join(display.add_socket_auto().expect("socket"));

    let client = move |path: &Path, wants: &AtomicBool| {
        let mut plain = Client::connect(path);
        let hidden = plain.global(LAYER_SHELL).expect("not hidden").name;
        let socket = dir.join("filter-app");
        let _open = sandbox(&mut plain, &socket, "app");
        let mut app = Client::connect(&socket);
        assert!(!app.sees(LAYER_SHELL));
        assert!(app.sees("wl_seat"));
        assert!(app.sees("wl_shm"));
        let refusal = Client::connect(&socket).guess(hidden);
        assert_eq!(refusal, Client::connect(&socket).guess(9999));

        wants.store(true, Ordering::SeqCst);
        while !plain.sees(LATE_FOR_ALL) {
            std::thread::sleep(Duration::from_millis(1));
            plain.sync();
        }
        app.sync();
        assert!(plain.sees(LATE));
        assert!(app.sees(LATE_FOR_ALL));
        assert!(!app.sees(LATE));

        // A filter that panics hides all.
        let socket = dir.join("filter-other");
        let _open = sandbox(&mut plain, &socket, "other");
        let other = Client::connect(&socket);
        assert!(other.globals.contents().clone_list().is_empty());
    };
    serve(&display, &path, client, || {
        runtime
            .create_virtual_pointer_manager(&display)
            .expect("late");
        runtime
            .create_virtual_keyboard_manager(&display)
            .expect("late for all");
    });
}

#[test]
fn nothing_is_seen_when_the_runtime_is_gone() {
    let _serial = common::headless_guard();
    common::headless_env();
    let dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    // It would keep the runtime, and that it, if it could have one.
    let owned = Arc::new(());
    let kept = owned.clone();
    let filter = move |_: &GlobalRequest<'_>| Arc::strong_count(&kept) > 0;
    runtime.set_global_filter(&display, filter).expect("filter");
    let path = dir.join(display.add_socket_auto().expect("socket"));
    let all = |path: &Path| Client::connect(path).globals.contents().clone_list();
    serve(
        &display,
        &path,
        move |path, _| assert!(!all(path).is_empty()),
        || {},
    );
    drop(runtime);
    serve(
        &display,
        &path,
        move |path, _| assert!(all(path).is_empty()),
        || {},
    );
    assert_eq!(Arc::strong_count(&owned), 2);
    drop(backend);
    drop(display);
    assert_eq!(Arc::strong_count(&owned), 1);
}

unsafe extern "C" {
    fn getuid() -> u32;
    fn getgid() -> u32;
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Log {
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

delegate_noop!(Log: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(Log: wp_security_context_manager_v1::WpSecurityContextManagerV1);
delegate_noop!(Log: wp_security_context_v1::WpSecurityContextV1);
