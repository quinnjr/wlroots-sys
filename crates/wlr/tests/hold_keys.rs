//! Which keys a client is told of, and when: with [`wlr::Runtime::hold_keys`], and
//! for keys that come while a handler runs.
//!
//! The client is a real one. It has a window and a menu, and logs what its
//! `wl_keyboard` says. The virtual keyboards that are typed on are another one's: the
//! keys of an input method's own do not go to its grab.

mod common;

use std::cell::Cell;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use common::client::ClientThread;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_v1,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2, zwp_input_method_manager_v2, zwp_input_method_v2,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use wlr::{
    Backend, Display, Interest, KeyEvent, LayerSurface, LayerSurfaceId, PopupId, Readiness,
    Runtime, SourceId, Toplevel, ToplevelId, Until,
};
use wlr_sys as sys;

const LONG: Duration = Duration::from_secs(20);

const A: u32 = 30;
const B: u32 = 48;
const C: u32 = 46;
const SPACE: u32 = 57;
const SHIFT: u32 = 42;

const KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "test" {
    minimum = 8; maximum = 255;
    <A> = 38; <B> = 56; <C> = 54; <SPCE> = 65; <LFSH> = 50;
};
xkb_types "test" {
    type "ONE_LEVEL" { modifiers = none; level_name[Level1] = "Any"; };
    type "TWO_LEVEL" {
        modifiers = Shift; map[Shift] = Level2;
        level_name[Level1] = "Base"; level_name[Level2] = "Shift";
    };
    type "ALPHABETIC" {
        modifiers = Shift; map[Shift] = Level2;
        level_name[Level1] = "Base"; level_name[Level2] = "Shift";
    };
};
xkb_compatibility "test" {
    interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods); };
};
xkb_symbols "test" {
    key <A> { [ a, A ] }; key <B> { [ b, B ] }; key <C> { [ c, C ] };
    key <SPCE> { [ space ] }; key <LFSH> { [ Shift_L ] };
    modifier_map Shift { <LFSH> };
};
};"#;

type Command = Box<dyn FnOnce(&mut App) + Send>;
/// What to do in the handler of a key, and whether it consumes that.
type Answer = Box<dyn FnOnce(&mut App) -> bool + Send>;

struct App {
    runtime: Runtime,
    commands: Receiver<Command>,
    wake: UnixStream,
    window: Option<ToplevelId>,
    menu: Option<LayerSurfaceId>,
    popup: Option<PopupId>,
    /// For the next press or release of a key.
    answers: Vec<(u32, bool, Answer)>,
    /// What the handler was called for.
    handled: Vec<(u32, bool)>,
    done: bool,
}

impl App {
    fn focus_window(&self) {
        let window = self.window.expect("a window");
        self.runtime.focus_toplevel_keyboard(window).expect("focus");
    }

    fn focus_menu(&self) {
        let menu = self.menu.expect("a menu");
        self.runtime.focus_layer_keyboard(menu).expect("focus");
    }

    fn send_to_menu(&self) -> Option<usize> {
        self.runtime.send_held_keys(self.menu.expect("a menu"))
    }

    fn hold(&self) {
        self.runtime.hold_keys(LONG).expect("hold");
    }

    /// Have the keyboard send a key right now, in a handler.
    fn key_now(&self, keycode: u32, pressed: bool) {
        let keyboards = self.runtime.rt_debug_virtual_keyboards();
        let mut event = sys::wlr_keyboard_key_event {
            time_msec: 0,
            keycode,
            update_state: false,
            state: if pressed {
                sys::wl_keyboard_key_state::WL_KEYBOARD_KEY_STATE_PRESSED
            } else {
                sys::wl_keyboard_key_state::WL_KEYBOARD_KEY_STATE_RELEASED
            },
        };
        // SAFETY: a tracked virtual keyboard is live.
        unsafe { sys::wlr_keyboard_notify_key(keyboards[0].as_ptr(), &raw mut event) };
    }

    /// Have the modifiers of the keyboard change right now, in a handler.
    fn modifiers_now(&self, depressed: u32) {
        let keyboards = self.runtime.rt_debug_virtual_keyboards();
        // SAFETY: as in `key_now`.
        unsafe { sys::wlr_keyboard_notify_modifiers(keyboards[0].as_ptr(), depressed, 0, 0, 0) };
    }
}

impl wlr::OutputHandler for App {}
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
        self.window = Some(toplevel.id());
    }
    fn layer_surface_commit(&mut self, surface: &LayerSurface<'_>) {
        if self.menu.is_none() {
            self.runtime.configure_layer_surface(surface.id(), 64, 64);
        }
    }
    fn popup_mapped(&mut self, id: PopupId) {
        self.popup = Some(id);
    }
    fn layer_surface_mapped(&mut self, id: LayerSurfaceId) {
        self.menu = Some(id);
    }
}
impl wlr::SeatHandler for App {
    fn key(&mut self, event: &KeyEvent<'_>) -> bool {
        let key = (event.keycode(), event.pressed());
        self.handled.push(key);
        let same = |answer: &(u32, bool, Answer)| (answer.0, answer.1) == key;
        match self.answers.iter().position(same) {
            Some(at) => (self.answers.remove(at).2)(self),
            None => false,
        }
    }
}

/// What the client was told, in short: `+30` and `-30` for a key, `^1` for the
/// modifiers, `window [30]` or `menu []` for the focus, and `leave`. What the
/// input method was told begins with `im`.
#[derive(Default)]
struct Log {
    window: Option<wl_surface::WlSurface>,
    popup: Option<wl_surface::WlSurface>,
    lines: Vec<String>,
    modifiers: Option<String>,
    /// The input method's.
    grab: Option<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2>,
    /// It does not let go of it when it is deactivated.
    keeps_grab: bool,
}

impl Log {
    /// Modifiers only when they are others.
    fn modifiers(&mut self, line: String) {
        if self.modifiers.as_ref() != Some(&line) {
            self.lines.push(line.clone());
            self.modifiers = Some(line);
        }
    }
}

/// The one that types.
struct Typist {
    queue: EventQueue<Log>,
    log: Log,
    seat: wl_seat::WlSeat,
    manager: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
}

impl Typist {
    fn new(stream: UnixStream) -> Self {
        let connection = Connection::from_socket(stream).expect("connection");
        let (globals, queue) = registry_queue_init::<Log>(&connection).expect("globals");
        let qh = queue.handle();
        Self {
            seat: globals.bind(&qh, 1..=5, ()).expect("wl_seat"),
            manager: globals.bind(&qh, 1..=1, ()).expect("virtual keyboards"),
            queue,
            log: Log::default(),
        }
    }

    fn sync(&mut self) {
        self.queue.roundtrip(&mut self.log).expect("roundtrip");
    }
}

struct Client {
    typist: Typist,
    queue: EventQueue<Log>,
    globals: GlobalList,
    compositor: wl_compositor::WlCompositor,
    shell: xdg_wm_base::XdgWmBase,
    window: Option<xdg_surface::XdgSurface>,
    buffer: Option<wl_buffer::WlBuffer>,
    input_method: Option<zwp_input_method_v2::ZwpInputMethodV2>,
    field: Option<zwp_text_input_v3::ZwpTextInputV3>,
    log: Log,
    seat: wl_seat::WlSeat,
    keyboards: Vec<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    commands: Sender<Command>,
    wake: UnixStream,
    time: Cell<u32>,
}

impl Client {
    fn new([stream, typist]: [UnixStream; 2], commands: Sender<Command>, wake: UnixStream) -> Self {
        let connection = Connection::from_socket(stream).expect("connection");
        let (globals, queue) = registry_queue_init::<Log>(&connection).expect("globals");
        let qh = queue.handle();
        let seat = globals.bind(&qh, 1..=5, ()).expect("wl_seat");
        let mut client = Self {
            typist: Typist::new(typist),
            compositor: globals.bind(&qh, 1..=4, ()).expect("compositor"),
            shell: globals.bind(&qh, 1..=1, ()).expect("xdg"),
            window: None,
            buffer: None,
            input_method: None,
            field: None,
            queue,
            globals,
            log: Log::default(),
            seat,
            keyboards: Vec::new(),
            commands,
            wake,
            time: Cell::new(0),
        };
        client.add_keyboard();
        client.seat.get_keyboard(&qh, ());

        let layers: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
            client.globals.bind(&qh, 1..=4, ()).expect("layer shell");
        let shm: wl_shm::WlShm = client.globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        let path = common::shm_path_for("hold-keys");
        let file = common::create_shm_backing(&path, 64 * 64 * 4);
        let _ = std::fs::remove_file(&path);
        let pool = shm.create_pool(file.as_fd(), 64 * 64 * 4, &qh, ());
        let buffer = pool.create_buffer(0, 64, 64, 256, wl_shm::Format::Argb8888, &qh, ());

        let window = client.compositor.create_surface(&qh, ());
        let xdg = client.shell.get_xdg_surface(&window, &qh, ());
        xdg.get_toplevel(&qh, ());
        client.window = Some(xdg);
        let menu = client.compositor.create_surface(&qh, ());
        let top = zwlr_layer_shell_v1::Layer::Top;
        let layer = layers.get_layer_surface(&menu, None, top, "menu".into(), &qh, ());
        layer.set_size(64, 64);
        layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        for surface in [&window, &menu] {
            surface.commit();
        }
        client.sync();
        client.sync();
        for surface in [&window, &menu] {
            surface.attach(Some(&buffer), 0, 0);
            surface.commit();
        }
        client.sync();
        client.log.window = Some(window);
        client.buffer = Some(buffer);
        client.run(|app| app.focus_window());
        assert_eq!(client.told(), ["window []", "^0"]);
        client
    }

    /// Have all that was typed until now arrive, and then what the client asked for.
    fn sync(&mut self) {
        self.typist.sync();
        self.queue.roundtrip(&mut self.log).expect("roundtrip");
    }

    /// Open a popup of the window, which grabs.
    fn open_popup(&mut self) {
        self.sync();
        let qh = self.queue.handle();
        let positioner = self.shell.create_positioner(&qh, ());
        positioner.set_size(64, 64);
        positioner.set_anchor_rect(0, 0, 1, 1);
        let surface = self.compositor.create_surface(&qh, ());
        let popup = self.shell.get_xdg_surface(&surface, &qh, ()).get_popup(
            self.window.as_ref(),
            &positioner,
            &qh,
            (),
        );
        popup.grab(&self.seat, 0);
        surface.commit();
        self.sync();
        self.sync();
        surface.attach(self.buffer.as_ref(), 0, 0);
        surface.commit();
        self.sync();
        self.log.popup = Some(surface);
    }

    /// Bind an input method that grabs the keyboard, until it is deactivated.
    fn add_input_method(&mut self) {
        self.sync();
        let qh = self.queue.handle();
        let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 =
            self.globals.bind(&qh, 1..=1, ()).expect("input methods");
        let input_method = manager.get_input_method(&self.seat, &qh, ());
        self.log.grab = Some(input_method.grab_keyboard(&qh, ()));
        self.input_method = Some(input_method);
        self.sync();
    }

    fn grab_again(&mut self) {
        self.sync();
        let input_method = self.input_method.as_ref().expect("an input method");
        self.log.grab = Some(input_method.grab_keyboard(&self.queue.handle(), ()));
        self.told();
    }

    fn enable_text_field(&mut self) {
        self.sync();
        let field = self.field.as_ref().expect("a field");
        // As a client does when the focus leaves.
        field.disable();
        field.commit();
        field.enable();
        field.commit();
        self.sync();
    }

    /// Have a text field in the window, which has the focus.
    fn add_text_field(&mut self) {
        let qh = self.queue.handle();
        let manager: zwp_text_input_manager_v3::ZwpTextInputManagerV3 =
            self.globals.bind(&qh, 1..=1, ()).expect("text inputs");
        self.field = Some(manager.get_text_input(&self.seat, &qh, ()));
        self.enable_text_field();
    }

    /// Upload a keymap, in which `b` is another key if it is `other`.
    fn keymap(&self, keyboard: usize, other: bool) {
        let mut keymap = KEYMAP.to_owned();
        if other {
            keymap = keymap.replace("[ b, B ]", "[ x, X ]");
        }
        let path = common::shm_path_for("hold-keys-map");
        let size = keymap.len() as u64 + 1;
        let mut file = common::create_shm_backing(&path, size);
        let _ = std::fs::remove_file(&path);
        file.write_all(keymap.as_bytes()).expect("write");
        let format = wl_keyboard::KeymapFormat::XkbV1 as u32;
        self.keyboards[keyboard].keymap(format, file.as_fd(), size as u32);
    }

    /// Add a keyboard, which becomes the seat's.
    fn add_keyboard(&mut self) {
        let qh = self.typist.queue.handle();
        let manager = &self.typist.manager;
        let keyboard = manager.create_virtual_keyboard(&self.typist.seat, &qh, ());
        self.keyboards.push(keyboard);
        self.keymap(self.keyboards.len() - 1, false);
        self.sync();
    }

    fn key_of(&self, keyboard: usize, keycode: u32, pressed: bool) {
        self.time.set(self.time.get() + 1);
        self.keyboards[keyboard].key(self.time.get(), keycode, u32::from(pressed));
    }

    fn press(&self, keycode: u32) {
        self.key_of(0, keycode, true);
    }

    fn release(&self, keycode: u32) {
        self.key_of(0, keycode, false);
    }

    fn tap(&self, keycode: u32) {
        self.press(keycode);
        self.release(keycode);
    }

    fn modifiers(&self, depressed: u32) {
        self.keyboards[0].modifiers(depressed, 0, 0, 0);
    }

    /// Run this in a handler of the compositor, once it has all that was typed.
    fn run<T: Send + 'static>(
        &mut self,
        command: impl FnOnce(&mut App) -> T + Send + 'static,
    ) -> T {
        self.sync();
        let (answer, answers) = channel();
        let command: Command = Box::new(move |app| {
            let _ = answer.send(command(app));
        });
        self.commands.send(command).expect("send");
        self.wake.write_all(&[1]).expect("wake");
        let answer = answers.recv_timeout(LONG).expect("an answer");
        self.sync();
        answer
    }

    fn answer(
        &mut self,
        keycode: u32,
        pressed: bool,
        answer: impl FnOnce(&mut App) -> bool + Send + 'static,
    ) {
        self.run(move |app| app.answers.push((keycode, pressed, Box::new(answer))));
    }

    /// What came since the last time.
    fn told(&mut self) -> Vec<String> {
        self.sync();
        std::mem::take(&mut self.log.lines)
    }

    /// Focus the menu and hand it the keys.
    fn hand_over(&mut self) -> Option<usize> {
        self.run(|app| {
            app.focus_menu();
            app.send_to_menu()
        })
    }
}

fn with_client(body: impl FnOnce(&mut Client) + Send + 'static) {
    let _serial = common::headless_guard();
    common::headless_env();
    let dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_xdg_shell(&display, 3).expect("xdg-shell");
    runtime
        .create_layer_shell(&display, 4)
        .expect("layer-shell");
    runtime.create_seat(&display, "seat0").expect("seat");
    runtime
        .create_virtual_keyboard_manager(&display)
        .expect("virtual keyboards");
    runtime
        .create_input_method_manager(&display)
        .expect("input methods");
    runtime
        .create_text_input_manager(&display)
        .expect("text inputs");
    runtime
        .create_session_lock_manager(&display)
        .expect("session lock");
    assert_eq!(runtime.hold_keys(LONG), None, "no run");
    let socket = display.add_socket_auto().expect("socket");
    let path = dir.join(socket);
    let streams = [(); 2].map(|()| common::connect_socket(&path));
    let (commands, receiver) = channel();
    let (wake, woken) = UnixStream::pair().expect("a pair of sockets");
    let fd = woken.try_clone().expect("clone");
    runtime.add_fd(fd.into(), Interest::READABLE);
    let thread = ClientThread::spawn(&path, move || {
        let mut client = Client::new(streams, commands, wake);
        body(&mut client);
    });
    let mut app = App {
        runtime: runtime.clone(),
        commands: receiver,
        wake: woken,
        window: None,
        menu: None,
        popup: None,
        answers: Vec::new(),
        handled: Vec::new(),
        done: false,
    };
    backend
        .run_all(&display, &mut app, &runtime, Until::Stop)
        .expect("run");
    thread.join().expect("client");
    assert!(!runtime.is_holding_keys(), "the run ended");
    assert_eq!(
        runtime.send_held_keys(ToplevelId::dangling_for_test()),
        None
    );
    assert_eq!(runtime.hold_keys(LONG), None, "no run");
}

#[test]
fn held_keys_go_to_what_is_focused_at_the_end_in_order() {
    with_client(|client| {
        client.answer(SPACE, true, |app| {
            app.hold();
            true
        });
        client.press(SPACE);
        client.release(SPACE);
        client.tap(A);
        client.press(SHIFT);
        client.modifiers(1);
        client.tap(B);
        client.release(SHIFT);
        client.modifiers(0);
        client.press(C);
        // The release of a key that was not held goes to the window.
        assert_eq!(client.told(), ["-57"]);
        assert!(client.run(|app| app.runtime.is_holding_keys()));

        assert_eq!(client.hand_over(), Some(4));
        // Not `menu [46]`, as the press follows. It repeats from then on.
        assert_eq!(
            client.told(),
            [
                "leave", "menu []", "+30", "-30", "+42", "^1", "+48", "-48", "-42", "^0", "+46"
            ]
        );
        client.release(C);
        client.tap(A);
        assert_eq!(client.told(), ["-46", "+30", "-30"]);
        assert_eq!(client.hand_over(), None, "over");
        let handled = client.run(|app| app.handled.len());
        assert_eq!(handled, 12, "each when it was typed, and once");
    });
}

#[test]
fn the_receiver_begins_with_the_modifiers_of_the_first_key() {
    with_client(|client| {
        client.press(SHIFT);
        client.modifiers(1);
        assert_eq!(client.told(), ["+42", "^1"]);
        client.run(|app| app.hold());
        client.tap(A);
        client.release(SHIFT);
        client.modifiers(0);
        client.tap(B);
        // That was pressed before.
        assert_eq!(client.told(), ["-42"]);
        client.hand_over();
        assert_eq!(
            client.told(),
            ["leave", "menu []", "+30", "-30", "^0", "+48", "-48"]
        );
    });
}

#[test]
fn modifiers_that_no_held_key_was_before_are_told_at_once() {
    with_client(|client| {
        client.answer(SHIFT, true, |_| true);
        client.run(|app| {
            app.hold();
            app.key_now(SHIFT, true);
            app.modifiers_now(1);
            app.key_now(A, true);
            app.modifiers_now(0);
        });
        assert_eq!(client.told(), ["^1"]);
        client.hand_over();
        assert_eq!(client.told(), ["leave", "menu []", "+30", "^0"]);
    });
}

#[test]
fn a_key_that_was_down_before_is_the_receivers_as_ever() {
    with_client(|client| {
        client.press(A);
        client.run(|app| app.hold());
        client.press(B);
        client.hand_over();
        client.release(A);
        client.release(B);
        assert_eq!(
            client.told(),
            ["+30", "leave", "menu [30]", "+48", "-30", "-48"]
        );
    });
}

#[test]
fn dropped_keys_are_not_heard_of() {
    with_client(|client| {
        client.run(|app| app.hold());
        client.tap(A);
        client.press(B);
        client.press(SHIFT);
        client.modifiers(1);
        assert!(client.told().is_empty());
        assert_eq!(client.run(|app| app.runtime.drop_held_keys()), Some(3));
        // The modifiers are as they are.
        assert_eq!(client.told(), ["^1"]);
        client.run(|app| app.focus_menu());
        assert_eq!(client.told(), ["leave", "menu []"]);
        client.release(B);
        assert!(client.told().is_empty());
        client.tap(B);
        assert_eq!(client.told(), ["+48", "-48"]);
        assert_eq!(client.run(|app| app.runtime.drop_held_keys()), None);
    });
}

#[test]
fn a_hold_ends_by_itself() {
    with_client(|client| {
        let hold = |app: &mut App| app.runtime.hold_keys(Duration::from_secs(1));
        assert_eq!(client.run(hold), Some(()));
        client.press(A);
        client.modifiers(1);
        assert!(client.told().is_empty());
        std::thread::sleep(Duration::from_millis(1500));
        // Nothing but the timer could have it say that.
        assert_eq!(client.told(), ["^1"]);
        assert_eq!(client.hand_over(), None);
        client.release(A);
        client.tap(B);
        assert_eq!(client.told(), ["leave", "menu []", "+48", "-48"]);
        // At once is as good as never, but it is not for ever.
        client.run(|app| app.runtime.hold_keys(Duration::ZERO));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!client.run(|app| app.runtime.is_holding_keys()));
    });
}

#[test]
fn a_hold_ends_in_time_though_the_loop_is_busy() {
    with_client(|client| {
        client.run(|app| {
            app.runtime.hold_keys(Duration::from_millis(20));
            std::thread::sleep(Duration::from_millis(60));
            assert!(!app.runtime.is_holding_keys());
            app.runtime.hold_keys(Duration::from_millis(20));
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(app.send_to_menu(), None);
        });
    });
}

#[test]
fn holding_again_keeps_the_keys_and_renews_the_limit() {
    with_client(|client| {
        client.run(|app| app.runtime.hold_keys(Duration::from_millis(1500)));
        client.press(A);
        client.run(|app| app.hold());
        std::thread::sleep(Duration::from_millis(1700));
        client.press(B);
        assert_eq!(client.hand_over(), Some(2));
        assert_eq!(client.told(), ["leave", "menu []", "+30", "+48"]);
    });
}

#[test]
fn the_lock_screen_gets_no_held_keys() {
    with_client(|client| {
        client.run(|app| app.hold());
        client.press(A);
        let qh = client.queue.handle();
        let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
            client.globals.bind(&qh, 1..=1, ()).expect("lock manager");
        let _lock = manager.lock(&qh, ());
        client.run(|app| {
            assert!(app.runtime.is_session_locked());
            assert!(!app.runtime.is_holding_keys());
            assert_eq!(app.send_to_menu(), None);
            assert_eq!(app.runtime.hold_keys(LONG), None);
        });
        client.release(A);
        assert_eq!(client.told(), ["leave"]);
    });
}

fn focus_popup(app: &mut App) -> PopupId {
    let popup = app.popup.expect("a popup");
    app.runtime.focus_popup_keyboard(popup).expect("focus");
    popup
}

#[test]
fn a_popup_with_a_grab_is_sent_the_held_keys_once() {
    with_client(|client| {
        client.press(SHIFT);
        client.modifiers(1);
        client.told();
        client.run(|app| app.hold());
        client.press(A);
        client.release(SHIFT);
        client.modifiers(0);
        client.told();
        client.open_popup();
        let sent = client.run(|app| {
            let popup = focus_popup(app);
            app.runtime.send_held_keys(popup)
        });
        assert_eq!(sent, Some(1));
        client.release(A);
        assert_eq!(client.told(), ["leave", "popup []", "+30", "^0", "-30"]);
    });
}

#[test]
fn a_popup_with_a_grab_does_not_hear_of_dropped_keys() {
    with_client(|client| {
        client.run(|app| app.hold());
        client.press(A);
        client.open_popup();
        client.run(|app| {
            app.runtime.drop_held_keys();
            focus_popup(app);
        });
        client.release(A);
        client.tap(B);
        assert_eq!(client.told(), ["leave", "popup []", "+48", "-48"]);
    });
}

#[test]
fn held_keys_go_to_nothing_else_than_they_are_for() {
    with_client(|client| {
        // The menu is refused the focus.
        client.open_popup();
        client.run(|app| {
            focus_popup(app);
            app.hold();
        });
        client.told();
        client.press(A);
        let sent = client.run(|app| {
            let menu = app.menu.expect("a menu");
            assert_eq!(app.runtime.focus_layer_keyboard(menu), None);
            app.send_to_menu()
        });
        assert_eq!(sent, None);
        assert!(!client.run(|app| app.runtime.is_holding_keys()));
        client.release(A);
        assert!(client.told().is_empty());

        // Nor does the key go astray that has this happen.
        client.run(|app| app.hold());
        client.press(A);
        client.answer(B, true, |app| {
            assert_eq!(app.send_to_menu(), None);
            false
        });
        client.tap(B);
        client.release(A);
        assert!(client.told().is_empty());
        client.tap(C);
        assert_eq!(client.told(), ["+46", "-46"]);

        let window = client.run(|app| {
            app.hold();
            app.runtime.send_held_keys(app.window.expect("a window"))
        });
        assert_eq!(window, None);
    });
}

#[test]
fn the_window_that_kept_the_focus_can_have_them() {
    with_client(|client| {
        client.run(|app| app.hold());
        client.tap(A);
        let sent = client.run(|app| app.runtime.send_held_keys(app.window.expect("a window")));
        assert_eq!(sent, Some(1));
        assert_eq!(client.told(), ["+30", "-30"]);
    });
}

#[test]
fn a_hold_ends_when_the_keymap_changes() {
    with_client(|client| {
        client.run(|app| app.hold());
        client.press(B);
        // Another layout, or the same keymap again, does not matter.
        client.keyboards[0].modifiers(0, 0, 0, 1);
        client.keyboards[0].modifiers(0, 0, 0, 0);
        client.keymap(0, false);
        client.add_keyboard();
        // Nor what another keyboard has.
        client.keymap(0, true);
        assert!(client.run(|app| app.runtime.is_holding_keys()));
        client.keymap(1, true);
        assert!(!client.run(|app| app.runtime.is_holding_keys()));
        assert_eq!(client.hand_over(), None);
        client.release(B);
        assert!(!client.told().iter().any(|line| line.ends_with("48")));
    });
}

#[test]
fn a_key_is_not_pressed_twice() {
    with_client(|client| {
        // Before the hold, and in it: the release is that of the first.
        client.press(A);
        client.press(A);
        assert_eq!(client.told(), ["+30"]);
        client.run(|app| app.hold());
        client.press(A);
        client.press(B);
        client.press(B);
        client.release(A);
        assert_eq!(client.told(), ["-30"]);
        assert_eq!(client.run(|app| app.runtime.drop_held_keys()), Some(1));
        client.press(B);
        client.release(B);
        client.tap(B);
        assert_eq!(client.told(), ["+48", "-48"]);
    });
}

#[test]
fn a_run_that_ends_in_a_hold_drops_it() {
    // `with_client` looks at it afterwards.
    with_client(|client| {
        client.run(|app| app.hold());
        client.press(A);
    });
}

#[test]
fn the_keys_of_all_keyboards_are_held_in_order() {
    with_client(|client| {
        client.add_keyboard();
        client.run(|app| app.hold());
        client.key_of(0, A, true);
        client.key_of(1, B, true);
        client.key_of(0, A, false);
        client.key_of(1, B, false);
        assert!(client.told().is_empty());
        assert_eq!(client.hand_over(), Some(2));
        assert_eq!(
            client.told(),
            ["leave", "menu []", "+30", "+48", "-30", "-48"]
        );
    });
}

#[test]
fn a_hold_ends_with_a_keyboard_that_it_has_keys_of() {
    with_client(|client| {
        client.add_keyboard();
        client.run(|app| app.hold());
        client.keyboards.remove(0).destroy();
        assert!(client.run(|app| app.runtime.is_holding_keys()), "unused");

        client.add_keyboard();
        client.key_of(0, A, true);
        client.key_of(1, B, true);
        client.keyboards.remove(0).destroy();
        assert!(!client.run(|app| app.runtime.is_holding_keys()));
        client.key_of(0, B, false);
        client.key_of(0, C, true);
        assert_eq!(client.told(), ["+46"]);

        // The seat's own ends it with no key of it held.
        client.run(|app| app.hold());
        client.keyboards.remove(0).destroy();
        assert!(!client.run(|app| app.runtime.is_holding_keys()));
        assert_eq!(client.told(), ["-46", "leave"]);
    });
}

#[test]
fn an_input_method_that_is_active_gets_the_held_keys() {
    with_client(|client| {
        client.add_input_method();
        client.add_text_field();
        assert!(client.run(|app| app.runtime.input_method_active()));
        client.press(A);
        client.run(|app| app.hold());
        client.told();
        client.release(A);
        client.modifiers(1);
        client.press(B);
        client.modifiers(0);
        assert_eq!(client.told(), ["im-30", "im^1"]);
        let sent = client.run(|app| app.runtime.send_held_keys(app.window.expect("a window")));
        assert_eq!(sent, Some(1));
        client.release(B);
        assert_eq!(client.told(), ["im+48", "im^0", "im-48"]);
    });
}

/// It is told that it is not active any more as the menu gets the focus, and lets
/// go of the keyboard for that. That takes it a while.
#[test]
fn an_input_method_that_is_no_longer_active_does_not_get_the_held_keys() {
    with_client(|client| {
        client.add_input_method();
        client.add_text_field();
        client.press(A);
        client.run(|app| app.hold());
        assert_eq!(client.told(), ["im^0", "im+30"]);
        client.tap(B);
        client.modifiers(1);
        client.press(C);
        client.release(A);
        assert_eq!(client.told(), ["im-30"]);
        // What changes before it has let go is known after that.
        client.run(|app| {
            app.focus_menu();
            assert_eq!(app.send_to_menu(), Some(2));
            app.modifiers_now(0);
            app.key_now(B, true);
            app.key_now(B, false);
        });
        client.release(C);
        client.tap(A);
        assert_eq!(
            client.told(),
            [
                "im off", "leave", "menu []", "^0", "+48", "-48", "^1", "+46", "^0", "+48", "-48",
                "-46", "+30", "-30"
            ]
        );

        // It gets what is typed again as soon as it is active, or grabs again.
        client.run(|app| app.focus_window());
        client.told();
        client.grab_again();
        client.tap(A);
        assert_eq!(client.told(), ["im+30", "im-30"]);
    });
}

/// So is the key whose handler hands them over.
#[test]
fn nor_does_it_get_what_is_typed_after_them() {
    with_client(|client| {
        client.add_input_method();
        client.log.keeps_grab = true;
        client.add_text_field();
        client.press(C);
        client.run(|app| app.hold());
        client.press(A);
        client.answer(B, true, |app| {
            app.focus_menu();
            assert_eq!(app.send_to_menu(), Some(1));
            false
        });
        client.told();
        client.tap(B);
        client.release(A);
        // That it was told of the press of.
        client.release(C);
        client.tap(SPACE);
        let told = client.told();
        assert_eq!(
            told,
            [
                "im off",
                "leave",
                "menu [46]",
                "^0",
                "+30",
                "+48",
                "-48",
                "-30",
                "im-46",
                "+57",
                "-57"
            ]
        );

        // The text field has the focus again, and it is active with the same grab.
        // What modifiers there are is news to it.
        client.modifiers(4);
        assert_eq!(client.told(), ["^4"]);
        client.run(|app| app.focus_window());
        client.enable_text_field();
        assert!(client.run(|app| app.runtime.input_method_active()));
        let told = client.told();
        assert!(told.ends_with(&["im^4".into()]), "{told:?}");
        client.tap(A);
        assert_eq!(client.told(), ["im+30", "im-30"]);
    });
}

#[test]
fn a_shortcut_works_in_a_hold_and_is_not_handed_over() {
    with_client(|client| {
        client.run(|app| app.hold());
        client.press(A);
        client.answer(B, true, |_| true);
        client.tap(B);
        client.release(A);
        assert_eq!(client.hand_over(), Some(1));
        assert_eq!(client.told(), ["leave", "menu []", "+30", "-30"]);

        // The release of what was handed over is too, even if that is consumed.
        client.run(|app| app.hold());
        client.answer(A, false, |_| true);
        client.tap(A);
        client.hand_over();
        assert_eq!(client.told(), ["+30", "-30"]);
    });
}

#[test]
fn the_key_that_ends_a_hold_follows_what_was_held() {
    with_client(|client| {
        client.run(|app| app.hold());
        client.press(A);
        client.answer(B, true, |app| {
            app.focus_menu();
            app.send_to_menu();
            false
        });
        client.press(B);
        assert_eq!(client.told(), ["leave", "menu []", "+30", "+48"]);

        client.run(|app| app.hold());
        client.press(C);
        client.answer(SPACE, true, |app| {
            assert_eq!(app.runtime.drop_held_keys(), Some(1));
            false
        });
        client.tap(SPACE);
        assert_eq!(client.told(), ["+57", "-57"]);
    });
}

#[test]
fn more_keys_than_anybody_types_are_dropped() {
    with_client(|client| {
        client.run(|app| app.hold());
        for _ in 0..127 {
            client.tap(A);
        }
        client.press(B);
        client.tap(C);
        client.press(SPACE);
        client.release(B);
        assert_eq!(client.hand_over(), Some(128));
        let told = client.told();
        assert_eq!(told.len(), 2 + 128 * 2);
        assert_eq!(told[told.len() - 2..], ["+48", "-48"]);
        client.release(SPACE);
        client.tap(C);
        assert_eq!(client.told(), ["+46", "-46"]);
    });
}

#[test]
fn a_key_that_comes_during_a_handler_waits_for_the_answer() {
    with_client(|client| {
        client.answer(B, true, |_| true);
        client.answer(B, false, |_| true);
        client.run(|app| {
            app.key_now(A, true);
            app.key_now(B, true);
            app.key_now(B, false);
            app.key_now(A, false);
            // It is told of those later, so not here.
            app.focus_menu();
        });
        assert_eq!(client.told(), ["leave", "menu []", "+30", "-30"]);
    });
}

#[test]
fn keys_that_come_while_the_hold_begins_are_held() {
    with_client(|client| {
        client.answer(SPACE, true, |app| {
            app.key_now(A, true);
            app.hold();
            app.key_now(SPACE, false);
            app.key_now(B, true);
            true
        });
        client.press(SPACE);
        assert_eq!(client.told(), ["-57"]);
        assert_eq!(client.hand_over(), Some(2));
        assert_eq!(client.told(), ["leave", "menu []", "+30", "+48"]);
    });
}

#[test]
fn a_hand_over_waits_for_the_keys_that_were_not_handled_yet() {
    with_client(|client| {
        client.run(|app| app.hold());
        client.press(A);
        client.answer(B, true, |_| true);
        client.run(|app| {
            app.key_now(B, true);
            app.key_now(C, true);
            app.focus_menu();
            assert_eq!(app.send_to_menu(), Some(1));
        });
        assert_eq!(client.told(), ["leave", "menu []", "+30", "+46"]);
    });
}

#[test]
fn keys_that_were_not_handled_yet_are_dropped_too() {
    with_client(|client| {
        client.press(B);
        client.told();
        client.run(|app| {
            app.key_now(A, true);
            app.key_now(B, false);
            app.runtime.hold_keys(LONG);
            app.runtime.drop_held_keys();
        });
        // The press was typed in the hold. The release was not of such a one.
        assert_eq!(client.told(), ["-48"]);
        client.release(A);
        assert!(client.told().is_empty());
    });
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

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Log {
    fn event(
        log: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, keys, .. } => {
                let keys: Vec<u32> = keys
                    .as_chunks()
                    .0
                    .iter()
                    .map(|key| u32::from_ne_bytes(*key))
                    .collect();
                let name = if log.window.as_ref() == Some(&surface) {
                    "window"
                } else if log.popup.as_ref() == Some(&surface) {
                    "popup"
                } else {
                    "menu"
                };
                log.lines.push(format!("{name} {keys:?}"));
            }
            wl_keyboard::Event::Leave { .. } => log.lines.push("leave".into()),
            wl_keyboard::Event::Key { key, state, .. } => {
                let pressed = state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                let sign = if pressed { '+' } else { '-' };
                log.lines.push(format!("{sign}{key}"));
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                log.modifiers(format!("^{mods_depressed}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2, ()> for Log {
    fn event(
        log: &mut Self,
        _: &zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
        event: zwp_input_method_keyboard_grab_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_keyboard_grab_v2::Event::Key { key, state, .. } => {
                let pressed = state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                let sign = if pressed { '+' } else { '-' };
                log.lines.push(format!("im{sign}{key}"));
            }
            zwp_input_method_keyboard_grab_v2::Event::Modifiers { mods_depressed, .. } => {
                log.modifiers(format!("im^{mods_depressed}"));
            }
            _ => {}
        }
    }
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

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Log {
    fn event(
        _: &mut Self,
        surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            surface.ack_configure(serial);
        }
    }
}

impl Dispatch<zwp_input_method_v2::ZwpInputMethodV2, ()> for Log {
    fn event(
        log: &mut Self,
        _: &zwp_input_method_v2::ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_input_method_v2::Event::Deactivate = event {
            log.lines.push("im off".into());
            if !log.keeps_grab {
                log.grab.take().expect("a grab").release();
            }
        }
    }
}

delegate_noop!(Log: wl_compositor::WlCompositor);
delegate_noop!(Log: zwp_text_input_manager_v3::ZwpTextInputManagerV3);
delegate_noop!(Log: ignore zwp_text_input_v3::ZwpTextInputV3);
delegate_noop!(Log: wl_shm_pool::WlShmPool);
delegate_noop!(Log: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(Log: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Log: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
delegate_noop!(Log: zwp_input_method_manager_v2::ZwpInputMethodManagerV2);
delegate_noop!(Log: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(Log: ignore ext_session_lock_v1::ExtSessionLockV1);
delegate_noop!(Log: ignore wl_seat::WlSeat);
delegate_noop!(Log: ignore wl_shm::WlShm);
delegate_noop!(Log: ignore wl_buffer::WlBuffer);
delegate_noop!(Log: ignore wl_surface::WlSurface);
delegate_noop!(Log: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Log: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Log: ignore xdg_popup::XdgPopup);
delegate_noop!(Log: xdg_positioner::XdgPositioner);
