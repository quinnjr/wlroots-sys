//! Which surface has the pointer while a button is held, with popups that have a grab and
//! without.
//!
//! The clients are real ones, on a thread of their own, and log what they are told. They
//! have a window or popups of 64 by 64, and the last of them moves the pointer.

mod common;

use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use common::client::ClientThread;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_confined_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};
use wlr::{Backend, Display, Interest, Output, PopupParent, Readiness, Runtime, SourceId};
use wlr::{Toplevel, ToplevelId, Until};

const LONG: Duration = Duration::from_secs(20);
const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;
const SIZE: i32 = 64;

type Command = Box<dyn FnOnce(&mut App) + Send>;

struct App {
    runtime: Runtime,
    commands: Receiver<Command>,
    wake: UnixStream,
    /// In the order in which they came, each to the right of the one before.
    windows: Vec<ToplevelId>,
    done: bool,
}

impl wlr::OutputHandler for App {
    fn new_output(&mut self, output: &Output<'_>) {
        output.enable_with_preferred_mode().expect("a mode");
        self.runtime.init_output(output).expect("an output");
    }
    fn frame(&mut self, output: &Output<'_>) {
        let _ = self.runtime.commit_output(output);
    }
}
impl wlr::LoopHandler for App {
    fn should_stop(&mut self) -> bool {
        self.done
    }
}
impl wlr::FdHandler for App {
    fn fd_ready(&mut self, _source: SourceId, _fd: BorrowedFd<'_>, _readiness: Readiness) {
        let mut byte = [0];
        if self.wake.read(&mut byte).expect("read") == 0 {
            self.done = true;
            return;
        }
        let command = self.commands.recv().expect("a command");
        command(self);
    }
}
impl wlr::ToplevelHandler for App {
    fn mapped(&mut self, toplevel: &Toplevel<'_>) {
        let x = 200 * self.windows.len() as i32;
        self.runtime.set_toplevel_position(toplevel.id(), x, 0);
        self.windows.push(toplevel.id());
    }
}
impl wlr::SeatHandler for App {
    fn session_lock_requested(&mut self, _request: &wlr::SessionLockRequest) -> bool {
        true
    }
}

/// What a client was told of its pointer: `menu 5,5` for where it came in, `5,5` for where
/// it went, `+` and `-` for the left button, `+273` for another, `leave`, and `done` for a
/// popup, and `confined`. `drag 5,5` is where something that is dragged came in, and `drop` where it ended.
#[derive(Default)]
struct Log {
    lines: Vec<String>,
    serial: u32,
    pointer: Option<wl_pointer::WlPointer>,
    locked: bool,
    configured: Option<(i32, i32)>,
}

/// A surface with a role, which is mapped.
struct Shown {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    popup: Option<xdg_popup::XdgPopup>,
}

impl Shown {
    /// Once `client` has read what it is told of it: the library no longer knows whose
    /// surface an event was for after this.
    fn close(self, client: &mut Client) {
        client.sync();
        if let Some(popup) = self.popup {
            popup.destroy();
        }
        if let Some(toplevel) = self.toplevel {
            toplevel.destroy();
        }
        self.xdg.destroy();
        self.surface.destroy();
    }
}

struct Client {
    log: Log,
    queue: EventQueue<Log>,
    globals: GlobalList,
    seat: wl_seat::WlSeat,
    shell: xdg_wm_base::XdgWmBase,
    data: wl_data_device::WlDataDevice,
}

impl Client {
    fn connect(path: &Path) -> Self {
        let connection = Connection::from_socket(common::connect_socket(path)).expect("connect");
        let (globals, queue) = registry_queue_init::<Log>(&connection).expect("globals");
        let qh = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=5, ()).expect("wl_seat");
        let shell = globals.bind(&qh, 3..=3, ()).expect("xdg");
        let data: wl_data_device_manager::WlDataDeviceManager =
            globals.bind(&qh, 3..=3, ()).expect("data devices");
        let data = data.get_data_device(&seat, &qh, ());
        let mut client = Self {
            log: Log::default(),
            queue,
            globals,
            seat,
            shell,
            data,
        };
        client.sync();
        client
    }

    /// Twice, as it answers to some of what it is told.
    fn sync(&mut self) {
        self.queue.roundtrip(&mut self.log).expect("roundtrip");
        self.queue.roundtrip(&mut self.log).expect("roundtrip");
    }

    /// What came since the last time.
    fn told(&mut self) -> Vec<String> {
        self.sync();
        std::mem::take(&mut self.log.lines)
    }

    fn surface(&self, name: &'static str) -> wl_surface::WlSurface {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor =
            self.globals.bind(&qh, 1..=4, ()).expect("compositor");
        compositor.create_surface(&qh, name)
    }

    fn paint(&mut self, surface: &wl_surface::WlSurface, width: i32, height: i32) {
        let qh = self.queue.handle();
        let shm: wl_shm::WlShm = self.globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        let path = common::shm_path_for("pointer-grab");
        let size = width * height * 4;
        let file = common::create_shm_backing(&path, size as u64);
        let _ = std::fs::remove_file(&path);
        let pool = shm.create_pool(file.as_fd(), size, &qh, ());
        let format = wl_shm::Format::Argb8888;
        let buffer = pool.create_buffer(0, width, height, width * 4, format, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        self.sync();
    }

    fn window(&mut self, name: &'static str) -> Shown {
        let qh = self.queue.handle();
        let surface = self.surface(name);
        let xdg = self.shell.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        surface.commit();
        self.sync();
        self.paint(&surface, SIZE, SIZE);
        Shown {
            surface,
            xdg,
            toplevel: Some(toplevel),
            popup: None,
        }
    }

    /// A popup with a grab, right below the left half of `parent`.
    fn popup(&mut self, name: &'static str, parent: &Shown) -> Shown {
        let qh = self.queue.handle();
        let place = self.shell.create_positioner(&qh, ());
        place.set_size(SIZE, SIZE);
        place.set_anchor_rect(0, SIZE - 1, 1, 1);
        place.set_anchor(xdg_positioner::Anchor::BottomLeft);
        place.set_gravity(xdg_positioner::Gravity::BottomRight);
        let surface = self.surface(name);
        let xdg = self.shell.get_xdg_surface(&surface, &qh, ());
        let popup = xdg.get_popup(Some(&parent.xdg), &place, &qh, ());
        popup.grab(&self.seat, self.log.serial);
        surface.commit();
        self.sync();
        self.paint(&surface, SIZE, SIZE);
        Shown {
            surface,
            xdg,
            toplevel: None,
            popup: Some(popup),
        }
    }

    /// Drag something from this surface, by the last press.
    fn drag(&mut self, from: &Shown) -> wl_data_source::WlDataSource {
        let qh = self.queue.handle();
        let manager: wl_data_device_manager::WlDataDeviceManager =
            self.globals.bind(&qh, 3..=3, ()).expect("data devices");
        let source = manager.create_data_source(&qh, ());
        source.offer("text/plain".into());
        source.set_actions(wl_data_device_manager::DndAction::Copy);
        self.data
            .start_drag(Some(&source), &from.surface, None, self.log.serial);
        self.sync();
        source
    }

    fn lock(&mut self) -> ext_session_lock_v1::ExtSessionLockV1 {
        let qh = self.queue.handle();
        let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
            self.globals.bind(&qh, 1..=1, ()).expect("session lock");
        let output: wl_output::WlOutput = self.globals.bind(&qh, 1..=1, ()).expect("an output");
        let lock = manager.lock(&qh, ());
        let surface = self.surface("lock");
        lock.get_lock_surface(&surface, &output, &qh, ());
        self.sync();
        let (width, height) = self.log.configured.expect("a size");
        self.paint(&surface, width, height);
        let deadline = std::time::Instant::now() + LONG;
        while !self.log.locked {
            assert!(std::time::Instant::now() < deadline, "never locked");
            std::thread::sleep(Duration::from_millis(1));
            self.sync();
        }
        lock
    }
}

struct Stage {
    path: PathBuf,
    commands: Sender<Command>,
    wake: UnixStream,
    size: (u32, u32),
    /// The one with the pointer, which has no surface.
    hand: Option<(Client, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1)>,
}

impl Stage {
    fn connect(&self) -> Client {
        Client::connect(&self.path)
    }

    /// Run this in a handler of the compositor.
    fn run<T: Send + 'static>(
        &mut self,
        command: impl FnOnce(&mut App) -> T + Send + 'static,
    ) -> T {
        let (answer, answers) = channel();
        let command: Command = Box::new(move |app| {
            let _ = answer.send(command(app));
        });
        self.commands.send(command).expect("send");
        self.wake.write_all(&[1]).expect("wake");
        answers.recv_timeout(LONG).expect("an answer")
    }

    fn new_hand(&mut self) {
        let mut client = self.connect();
        let manager: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 = client
            .globals
            .bind(&client.queue.handle(), 1..=1, ())
            .expect("manager");
        let pointer =
            manager.create_virtual_pointer(Some(&client.seat), &client.queue.handle(), ());
        client.sync();
        self.hand = Some((client, pointer));
    }

    /// Move to this place of the output.
    fn to(&mut self, x: u32, y: u32) {
        let (width, height) = self.size;
        let (client, pointer) = self.hand.as_mut().expect("a pointer");
        pointer.motion_absolute(1, x, y, width, height);
        pointer.frame();
        client.sync();
    }

    fn button_of(&mut self, button: u32, pressed: bool) {
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        let (client, pointer) = self.hand.as_mut().expect("a pointer");
        pointer.button(1, button, state);
        pointer.frame();
        client.sync();
    }

    fn press(&mut self) {
        self.button_of(LEFT, true);
    }

    fn release(&mut self) {
        self.button_of(LEFT, false);
    }

    /// A client with a window at 0,0 and a popup below it, at 0,64, where the pointer is.
    fn menu(&mut self) -> (Client, Shown, Shown) {
        let mut client = self.connect();
        let window = client.window("window");
        self.to(5, 5);
        self.press();
        self.release();
        client.told();
        let menu = client.popup("menu", &window);
        self.to(5, 69);
        assert_eq!(client.told(), ["leave", "menu 5,5"]);
        (client, window, menu)
    }

    /// No button is held as far as the seat knows: the pointer goes where it is.
    fn nothing_is_held(&mut self, client: &mut Client) {
        self.to(900, 600);
        client.told();
        self.to(6, 6);
        assert_eq!(client.told(), ["window 6,6"]);
        self.press();
        self.release();
        assert_eq!(client.told(), ["+", "-"]);
    }
}

fn with_stage(body: impl FnOnce(&mut Stage) + Send + 'static) {
    let _serial = common::headless_guard();
    common::headless_env();
    let dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_xdg_shell(&display, 3).expect("xdg-shell");
    runtime.create_seat(&display, "seat0").expect("seat");
    runtime
        .create_virtual_pointer_manager(&display)
        .expect("virtual pointers");
    runtime
        .create_pointer_constraints_manager(&display)
        .expect("constraints");
    runtime
        .create_session_lock_manager(&display)
        .expect("session lock");
    let socket = display.add_socket_auto().expect("socket");
    let path = dir.join(socket);
    let (commands, receiver) = channel();
    let (wake, woken) = UnixStream::pair().expect("a pair of sockets");
    let fd = woken.try_clone().expect("clone");
    runtime.add_fd(fd.into(), Interest::READABLE);
    let mut stage = Stage {
        path: path.clone(),
        commands,
        wake,
        size: (0, 0),
        hand: None,
    };
    let thread = ClientThread::spawn(&path, move || {
        // Until the backend has started there is no output.
        let (width, height) = stage.run(|app| {
            let output = app.runtime.rt_debug_known_outputs()[0];
            // SAFETY: a known output is live.
            unsafe { ((*output).width, (*output).height) }
        });
        stage.size = (width as u32, height as u32);
        stage.new_hand();
        body(&mut stage);
    });
    let mut app = App {
        runtime: runtime.clone(),
        commands: receiver,
        wake: woken,
        windows: Vec::new(),
        done: false,
    };
    backend
        .run_all(&display, &mut app, &runtime, Until::Stop)
        .expect("run");
    thread.join().expect("client");
}

/// As a slider or a selection of text is, past the edge of the popup: onto the window of the
/// same client, beyond it, and onto the window of another. Each button has its release, and
/// none of it closes the popup.
// Mutation checks: end the implicit grab when popups have theirs; enter what is under the
// pointer before the release.
#[test]
fn what_is_pressed_in_a_popup_keeps_the_pointer() {
    with_stage(|stage| {
        let (mut client, _window, _menu) = stage.menu();
        let mut other = stage.connect();
        other.window("other");
        stage.press();
        stage.to(7, 70);
        assert_eq!(client.told(), ["+", "7,6"]);
        stage.to(7, 5);
        assert_eq!(client.told(), ["7,-59"], "on its own window");
        stage.release();
        assert_eq!(client.told(), ["-", "leave", "window 7,5"]);

        stage.to(5, 69);
        client.told();
        stage.press();
        stage.to(205, 5);
        assert_eq!(client.told(), ["+", "205,-59"], "on another's window");
        // Another button with it, which goes last.
        stage.button_of(RIGHT, true);
        stage.release();
        stage.to(5, 300);
        assert_eq!(client.told(), ["+273", "-", "5,236"], "on nothing");
        stage.to(205, 5);
        client.told();
        stage.button_of(RIGHT, false);
        assert_eq!(client.told(), ["-273", "leave"]);
        assert_eq!(other.told(), [""; 0], "the popups have the pointer");

        // A click outside closes it, and not on the release before.
        stage.press();
        let told = client.told();
        // wlroots may say so for each of its grabs.
        assert!(
            !told.is_empty() && told.iter().all(|line| line == "done"),
            "{told:?}"
        );
        stage.release();
        // It is told as soon as the popup has gone, which can be before this.
        stage.to(206, 6);
        let told = other.told();
        assert!(
            told[0].starts_with("other ") && told.last().is_some_and(|last| last.ends_with("6,6")),
            "{told:?}"
        );
        stage.nothing_is_held(&mut client);
    });
}

/// As in a menu bar: press, go on into the menu that opens, and let go over an item. That
/// has to know that the pointer came in, and then of the release.
// Mutation checks: keep what was pressed all the same; forget the button at the enter; do
// not record what was entered.
#[test]
fn a_menu_that_opens_on_a_press_gets_the_pointer_and_the_release() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        stage.to(5, 5);
        stage.press();
        client.told();
        let menu = client.popup("menu", &window);
        stage.to(6, 6);
        assert_eq!(client.told(), ["6,6"], "not in it yet");
        stage.to(5, 69);
        assert_eq!(client.told(), ["leave", "menu 5,5"]);
        stage.to(7, 70);
        assert_eq!(client.told(), ["7,6"]);
        stage.release();
        assert_eq!(client.told(), ["-"]);
        stage.press();
        // What is pressed now is not what opened it.
        stage.to(5, 5);
        stage.release();
        assert_eq!(client.told(), ["+", "5,-59", "-", "leave", "window 5,5"]);

        // A click opens it as well, and is all the window's.
        menu.close(&mut client);
        stage.press();
        client.popup("menu", &window);
        stage.release();
        stage.to(5, 69);
        assert_eq!(client.told(), ["+", "-", "leave", "menu 5,5"]);
    });
}

/// It is as in the menu itself, there and back, and on to what opened them all.
// Mutation check: take the one that was entered for the one that was pressed.
#[test]
fn a_submenu_may_open_with_the_button_held() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        stage.to(5, 5);
        stage.press();
        client.told();
        let menu = client.popup("menu", &window);
        stage.to(5, 69);
        assert_eq!(client.told(), ["leave", "menu 5,5"]);
        let submenu = client.popup("submenu", &menu);
        stage.to(5, 133);
        assert_eq!(client.told(), ["leave", "submenu 5,5"]);
        stage.to(5, 70);
        assert_eq!(client.told(), ["leave", "menu 5,6"]);
        stage.to(5, 134);
        client.told();
        // It goes with the pointer on it, and the menu has the button.
        submenu.close(&mut client);
        client.told();
        stage.to(5, 71);
        assert_eq!(client.told(), ["menu 5,7"]);
        stage.to(7, 7);
        assert_eq!(client.told(), ["leave", "window 7,7"]);
        stage.release();
        assert_eq!(client.told(), ["-"]);
        stage.nothing_is_held(&mut client);
    });
}

/// It keeps the pointer over what is not the client's, to hear of the release.
// Mutation checks: hand the pointer to any client; to nothing.
#[test]
fn a_menu_that_opened_on_a_press_may_be_left() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        let mut other = stage.connect();
        other.window("other");
        stage.to(5, 5);
        stage.press();
        client.told();
        client.popup("menu", &window);
        stage.to(5, 69);
        client.told();
        stage.to(205, 5);
        assert_eq!(client.told(), ["205,-59"], "on another's window");
        stage.to(5, 300);
        assert_eq!(client.told(), ["5,236"], "on nothing");
        stage.button_of(RIGHT, true);
        stage.release();
        stage.to(5, 70);
        stage.to(5, 5);
        assert_eq!(
            client.told(),
            ["+273", "-", "5,6", "leave", "window 5,5"],
            "a button is held still"
        );
        stage.to(205, 5);
        client.told();
        stage.button_of(RIGHT, false);
        assert_eq!(client.told(), ["-273", "leave"]);
        assert_eq!(other.told(), [""; 0]);
    });
}

/// As with the pointer moved along a menu bar. There are as many popups as before.
// Mutation checks: count the popups; let go of the button when the first one closes.
#[test]
fn a_menu_may_give_way_to_another_with_the_button_held() {
    with_stage(|stage| {
        // It was open before the press.
        let (mut client, window, menu) = stage.menu();
        stage.to(5, 5);
        stage.press();
        client.told();
        menu.close(&mut client);
        let menu = client.popup("second", &window);
        stage.to(5, 69);
        assert_eq!(client.told(), ["leave", "second 5,5"]);
        // The pointer is on it as it goes, and does not move.
        menu.close(&mut client);
        let menu = client.popup("third", &window);
        client.told();
        stage.release();
        assert_eq!(client.told(), ["third 5,5", "-"]);

        // With another button, which is held on, and with a move.
        stage.to(5, 5);
        stage.press();
        client.told();
        menu.close(&mut client);
        let menu = client.popup("fourth", &window);
        stage.to(5, 69);
        client.told();
        menu.close(&mut client);
        let menu = client.popup("fifth", &window);
        client.told();
        stage.to(6, 70);
        stage.button_of(RIGHT, true);
        stage.button_of(RIGHT, false);
        stage.release();
        assert_eq!(client.told(), ["fifth 6,6", "+273", "-273", "-"]);

        // With none after it the button is nobody's, as the window was told to forget it.
        stage.to(5, 5);
        stage.press();
        client.told();
        menu.close(&mut client);
        let menu = client.popup("sixth", &window);
        stage.to(5, 69);
        client.told();
        menu.close(&mut client);
        client.told();
        stage.to(5, 6);
        assert_eq!(client.told(), ["window 5,6"]);
        stage.release();
        assert_eq!(client.told(), [""; 0]);
        stage.nothing_is_held(&mut client);
    });
}

/// As a menu of the right button does. The release of the click is the window's, or it would
/// choose an item.
// Mutation check: go on into the menu with a release as well.
#[test]
fn a_menu_may_open_under_the_pointer() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        stage.to(5, 5);
        stage.press();
        client.popup("menu", &window);
        stage.run(|app| {
            let _ = app.runtime.set_toplevel_position(app.windows[0], 0, -60);
        });
        client.told();
        stage.release();
        assert_eq!(client.told(), ["-", "leave", "menu 5,1"]);
    });
}

/// The pointer has moved on since the last menu closed, and the button is nobody's from
/// then on, also if another one opens.
// Mutation check: keep the record of a grab that is over.
#[test]
fn a_menu_after_the_pointer_was_nowhere_does_not_get_the_release() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        stage.to(5, 5);
        stage.press();
        let menu = client.popup("menu", &window);
        stage.to(5, 69);
        menu.close(&mut client);
        client.told();
        stage.to(5, 300);
        client.popup("second", &window);
        stage.to(5, 69);
        stage.release();
        assert_eq!(client.told(), ["second 5,5"]);
    });
}

/// Then it is as with a slider again: the window has the pointer, wherever that is, until
/// the release or its end.
// Mutation checks: do not look whether there is a popup; let what is gone have the pointer.
#[test]
fn a_menu_that_opened_on_a_press_may_close() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        client.window("second");
        stage.to(5, 5);
        stage.press();
        let menu = client.popup("menu", &window);
        menu.close(&mut client);
        client.told();
        stage.to(205, 5);
        assert_eq!(client.told(), ["205,5"]);
        stage.release();
        assert_eq!(client.told(), ["-", "leave", "second 5,5"]);

        stage.to(5, 5);
        stage.press();
        window.close(&mut client);
        client.told();
        stage.to(205, 5);
        assert_eq!(client.told(), ["second 5,5"]);
    });
}

/// A window can be dragged by its menu bar, and go along with the pointer. What the client
/// is told is from where the pointer came in, as without a menu.
// Mutation check: enter what has the pointer already.
#[test]
fn a_window_may_move_after_a_press_opened_a_menu() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        stage.to(5, 5);
        stage.press();
        client.popup("menu", &window);
        client.told();
        stage.run(|app| {
            let _ = app.runtime.set_toplevel_position(app.windows[0], 10, 0);
        });
        stage.to(15, 6);
        assert_eq!(client.told(), ["15,6"]);
        stage.release();
        assert_eq!(client.told(), ["-", "5,6"]);
    });
}

/// It can't be what was pressed that opened it.
// Mutation check: do not look whose popup it is.
#[test]
fn a_popup_of_another_client_is_not_what_a_press_opened() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        let mut other = stage.connect();
        let its = other.window("other");
        stage.to(5, 5);
        stage.press();
        assert_eq!(client.told().last().expect("a press"), "+");
        let menu = client.popup("menu", &window);
        menu.close(&mut client);
        client.told();
        stage.run(|app| app.runtime.focus_toplevel_keyboard(app.windows[1]));
        other.popup("menu", &its);
        assert_eq!(other.told(), [""; 0], "it has its grab");
        client.told();
        stage.to(205, 69);
        assert_eq!(client.told(), ["205,69"]);
        stage.release();
        assert_eq!(client.told(), ["-", "leave"]);
        assert_eq!(other.told(), ["menu 5,5"]);

        // Nor is it after what did open has gone, with the pointer on it.
        let mut client = stage.connect();
        let window = client.window("third");
        stage.to(405, 5);
        stage.press();
        // It closed the other's, and is the window's own now.
        stage.release();
        stage.press();
        let menu = client.popup("menu", &window);
        stage.to(405, 69);
        assert_eq!(client.told().last().expect("it came in"), "menu 5,5");
        menu.close(&mut client);
        client.told();
        stage.run(|app| app.runtime.focus_toplevel_keyboard(app.windows[1]));
        other.told();
        other.popup("second", &its);
        stage.to(205, 69);
        stage.release();
        let told = other.told();
        assert!(!told.contains(&"-".into()), "{told:?}");
    });
}

/// It may want to keep the pointer where it is, as any that gets it.
// Mutation check: do not look for that.
#[test]
fn a_menu_that_opened_on_a_press_may_confine_the_pointer() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        stage.to(5, 5);
        stage.press();
        client.told();
        let menu = client.popup("menu", &window);
        let qh = client.queue.handle();
        let constraints: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1 =
            client.globals.bind(&qh, 1..=1, ()).expect("constraints");
        let pointer = client.log.pointer.clone().expect("a pointer");
        let lifetime = zwp_pointer_constraints_v1::Lifetime::Persistent;
        constraints.confine_pointer(&menu.surface, &pointer, None, lifetime, &qh, ());
        assert_eq!(client.told(), [""; 0]);
        stage.to(5, 69);
        assert_eq!(client.told(), ["leave", "menu 5,5", "confined"]);
    });
}

/// The menu that the pressed one is on stays open: the button is nobody's then, and wlroots
/// closes popups for one that no surface gets.
// Mutation check: send the release before what is under the pointer is entered.
#[test]
fn a_pressed_popup_may_close() {
    with_stage(|stage| {
        let (mut client, _window, menu) = stage.menu();
        let submenu = client.popup("submenu", &menu);
        stage.to(5, 133);
        assert_eq!(client.told(), ["leave", "submenu 5,5"]);
        stage.press();
        stage.to(5, 70);
        assert_eq!(client.told(), ["+", "5,-58"]);
        submenu.close(&mut client);
        client.told();
        stage.release();
        assert_eq!(client.told(), ["menu 5,6"]);
        stage.press();
        stage.release();
        assert_eq!(client.told(), ["+", "-"]);

        // Or it moves first.
        let submenu = client.popup("submenu", &menu);
        stage.to(5, 133);
        stage.press();
        submenu.close(&mut client);
        client.told();
        stage.to(5, 70);
        stage.release();
        assert_eq!(client.told(), ["menu 5,6"]);

        // The compositor closes them all.
        stage.press();
        client.told();
        let closed = stage.run(|app| {
            let window = app.windows[0];
            app.runtime.dismiss_popups_of(PopupParent::Toplevel(window))
        });
        assert_eq!(closed, 1);
        assert_eq!(client.told(), ["done"]);
        menu.close(&mut client);
        client.told();
        stage.to(5, 5);
        stage.release();
        assert_eq!(client.told(), ["window 5,5"]);
        stage.nothing_is_held(&mut client);
    });
}

/// It goes to what it is over, also when it comes from a popup and is over the window that
/// this belongs to.
// Mutation check: take a drag for a popup grab.
#[test]
fn a_drag_ends_what_a_press_began() {
    with_stage(|stage| {
        let (mut client, window, menu) = stage.menu();
        let mut other = stage.connect();
        other.window("other");
        stage.press();
        // Off the popup, which has the button all the same.
        stage.to(5, 60);
        client.told();
        let source = client.drag(&menu);
        stage.to(5, 5);
        let told = client.told();
        assert_eq!(told.last().expect("a drag"), "drag 5,5", "{told:?}");
        stage.to(205, 5);
        assert_eq!(client.told(), ["drag leave"]);
        assert_eq!(other.told(), ["drag 5,5"]);
        stage.release();
        assert_eq!(other.told()[0], "drop");
        source.destroy();
        menu.close(&mut client);
        client.told();
        stage.nothing_is_held(&mut client);
        drop(window);
    });
}

/// That may have come there since the last motion.
// Mutation check: send the release of a drag before what is under the pointer is entered.
#[test]
fn a_drop_goes_to_what_is_under_the_pointer_then() {
    with_stage(|stage| {
        let mut client = stage.connect();
        let window = client.window("window");
        let mut other = stage.connect();
        other.window("other");
        stage.to(5, 5);
        stage.press();
        client.told();
        client.drag(&window);
        stage.to(5, 100);
        client.told();
        stage.run(|app| {
            let _ = app.runtime.set_toplevel_position(app.windows[1], 0, 95);
        });
        assert_eq!(other.told(), [""; 0]);
        stage.release();
        assert_eq!(other.told()[0], "drag 5,5");
        assert_eq!(client.told(), [""; 0]);
    });
}

/// It takes the pointer at once, and nothing is held after it.
#[test]
fn a_lock_ends_what_a_press_in_a_popup_began() {
    with_stage(|stage| {
        let (mut client, _window, menu) = stage.menu();
        stage.press();
        client.told();
        let mut locker = stage.connect();
        let lock = locker.lock();
        let told = client.told();
        assert_eq!(told, ["done", "leave"]);
        stage.new_hand();
        stage.to(5, 70);
        assert_eq!(client.told(), [""; 0]);
        lock.unlock_and_destroy();
        locker.sync();
        menu.close(&mut client);
        client.told();
        stage.nothing_is_held(&mut client);
    });
}

/// A device that goes with a button down has let go of it, as after a switch to another
/// terminal.
#[test]
fn a_pointer_that_goes_lets_go() {
    with_stage(|stage| {
        let (mut client, _window, _menu) = stage.menu();
        stage.press();
        stage.to(5, 5);
        assert_eq!(client.told(), ["+", "5,-59"]);
        let (mut hand, pointer) = stage.hand.take().expect("a pointer");
        pointer.destroy();
        hand.sync();
        assert_eq!(client.told()[0], "-");
        stage.new_hand();
        stage.to(900, 600);
        client.told();
        stage.to(6, 6);
        assert_eq!(client.told().last().expect("the window"), "window 6,6");
    });
}

fn told_at(log: &mut Log, name: &str, x: f64, y: f64) {
    let name = if name.is_empty() {
        String::new()
    } else {
        format!("{name} ")
    };
    log.lines.push(format!("{name}{},{}", x.round(), y.round()));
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

impl Dispatch<wl_seat::WlSeat, ()> for Log {
    fn event(
        log: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            if let Some(pointer) = log.pointer.take() {
                pointer.release();
            }
            let has_pointer = u32::from(capabilities) & wl_seat::Capability::Pointer.bits() != 0;
            log.pointer = has_pointer.then(|| seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Log {
    fn event(
        log: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                let name = wayland_client::Proxy::data::<&'static str>(&surface);
                told_at(log, name.expect("a name"), surface_x, surface_y);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => told_at(log, "", surface_x, surface_y),
            wl_pointer::Event::Leave { .. } => log.lines.push("leave".into()),
            wl_pointer::Event::Button {
                button,
                state,
                serial,
                ..
            } => {
                let is_pressed = state == WEnum::Value(wl_pointer::ButtonState::Pressed);
                if is_pressed {
                    log.serial = serial;
                }
                let sign = if is_pressed { "+" } else { "-" };
                log.lines.push(if button == LEFT {
                    sign.into()
                } else {
                    format!("{sign}{button}")
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for Log {
    fn event(
        log: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                x, y, id, serial, ..
            } => {
                if let Some(offer) = id {
                    let copy = wl_data_device_manager::DndAction::Copy;
                    offer.accept(serial, Some("text/plain".into()));
                    offer.set_actions(copy, copy);
                }
                told_at(log, "drag", x, y);
            }
            wl_data_device::Event::Leave => log.lines.push("drag leave".into()),
            wl_data_device::Event::Drop => log.lines.push("drop".into()),
            _ => {}
        }
    }

    event_created_child!(Log, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Log {
    fn event(
        _: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for Log {
    fn event(
        log: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::PopupDone = event {
            log.lines.push("done".into());
        }
    }
}

impl Dispatch<zwp_confined_pointer_v1::ZwpConfinedPointerV1, ()> for Log {
    fn event(
        log: &mut Self,
        _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1,
        event: zwp_confined_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_confined_pointer_v1::Event::Confined = event {
            log.lines.push("confined".into());
        }
    }
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for Log {
    fn event(
        log: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        assert!(matches!(event, ext_session_lock_v1::Event::Locked));
        log.locked = true;
    }
}

impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, ()> for Log {
    fn event(
        log: &mut Self,
        surface: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        _: &(),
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
            log.configured = Some((width as i32, height as i32));
        }
    }
}

impl Dispatch<wl_surface::WlSurface, &'static str> for Log {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &&'static str,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Log: wl_compositor::WlCompositor);
delegate_noop!(Log: wl_shm_pool::WlShmPool);
delegate_noop!(Log: wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(Log: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(Log: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(Log: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(Log: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(Log: xdg_positioner::XdgPositioner);
delegate_noop!(Log: ignore wl_data_offer::WlDataOffer);
delegate_noop!(Log: ignore wl_data_source::WlDataSource);
delegate_noop!(Log: ignore wl_output::WlOutput);
delegate_noop!(Log: ignore wl_shm::WlShm);
delegate_noop!(Log: ignore wl_buffer::WlBuffer);
delegate_noop!(Log: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Log: ignore xdg_toplevel::XdgToplevel);
