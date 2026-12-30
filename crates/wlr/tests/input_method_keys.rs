//! Where the keys go that are typed while an input method has the keyboard, and those
//! that it sends on.
//!
//! The input method does as fcitx5 does. When a text field gets the focus it makes a
//! virtual keyboard, and grabs the keyboard. It gives its own the keymap that the grab
//! is told, and sends on with it every key that it has no use for. Without a keymap it
//! can do nothing with a key. When the field loses the focus it lets go of the grab
//! first, then of the keys, and then of the virtual keyboard.
//!
//! What the user types on is a `wlr_keyboard` that the test makes itself and has the
//! headless backend announce.

mod common;

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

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
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2, zwp_input_method_manager_v2, zwp_input_method_v2,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wlr::{
    Backend, Display, Interest, KeyEvent, Output, Readiness, Runtime, SourceId, Toplevel,
    ToplevelId, Until, VirtualInput,
};
use wlr_sys as sys;

const LONG: Duration = Duration::from_secs(20);

const A: u32 = 30;
const B: u32 = 48;
const C: u32 = 46;
const SHIFT: u32 = 42;

/// One that no real keyboard has.
const KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "theirs" { minimum = 8; maximum = 255; <A> = 38; <B> = 56; <C> = 54; };
xkb_types "theirs" { type "ONE_LEVEL" { modifiers = none; level_name[Level1] = "Any"; }; };
xkb_compatibility "theirs" { };
xkb_symbols "theirs" { key <A> { [ a ] }; key <B> { [ b ] }; key <C> { [ c ] }; };
};"#;

type Command = Box<dyn FnOnce(&mut App) + Send>;

struct App {
    runtime: Runtime,
    commands: Receiver<Command>,
    wake: UnixStream,
    windows: Vec<ToplevelId>,
    keyboards: Vec<*mut sys::wlr_keyboard>,
    /// What the handler was called for.
    heard: Vec<String>,
    /// The key that is a shortcut.
    shortcut: Option<u32>,
    /// Whether virtual keyboards count while the session is locked.
    allows: bool,
    done: bool,
}

impl App {
    fn plug_in(&mut self) {
        let output = self.runtime.rt_debug_known_outputs()[0];
        let kind: &'static sys::wlr_keyboard_impl = Box::leak(Box::new(sys::wlr_keyboard_impl {
            name: c"real".as_ptr(),
            led_update: None,
        }));
        // SAFETY: wlroots writes all of it, and it stays where it is until it is
        // finished. The output, and so its backend, is live.
        unsafe {
            let keyboard: *mut sys::wlr_keyboard = Box::into_raw(Box::new(std::mem::zeroed()));
            sys::wlr_keyboard_init(keyboard, kind, c"real".as_ptr());
            let device = &raw mut (*keyboard).base;
            self.keyboards.push(keyboard);
            let backend = (*output).backend;
            sys::wl_signal_emit_mutable(&raw mut (*backend).events.new_input, device.cast());
        }
    }

    fn unplug(&mut self) {
        let keyboard = self.keyboards.pop().expect("one");
        // SAFETY: `plug_in` made it, and nothing has it after this.
        unsafe {
            sys::wlr_keyboard_finish(keyboard);
            drop(Box::from_raw(keyboard));
        }
    }

    fn key_of(&mut self, keyboard: usize, keycode: u32, pressed: bool) {
        let mut event = sys::wlr_keyboard_key_event {
            time_msec: 0,
            keycode,
            update_state: true,
            state: if pressed {
                sys::wl_keyboard_key_state::WL_KEYBOARD_KEY_STATE_PRESSED
            } else {
                sys::wl_keyboard_key_state::WL_KEYBOARD_KEY_STATE_RELEASED
            },
        };
        // SAFETY: it is live.
        unsafe { sys::wlr_keyboard_notify_key(self.keyboards[keyboard], &raw mut event) };
    }

    fn focus(&self, window: usize) {
        let window = self.windows[window];
        self.runtime.focus_toplevel_keyboard(window).expect("focus");
    }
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
        self.windows.push(toplevel.id());
    }
}
impl wlr::SeatHandler for App {
    fn key(&mut self, event: &KeyEvent<'_>) -> bool {
        let sign = if event.pressed() { '+' } else { '-' };
        let shift = if event.modifiers().shift() { "^" } else { "" };
        self.heard.push(format!("{shift}{sign}{}", event.keycode()));
        event.pressed() && self.shortcut == Some(event.keycode())
    }
    fn session_lock_requested(&mut self, _request: &wlr::SessionLockRequest) -> bool {
        true
    }
    fn session_lock_changed(&mut self, locked: bool) {
        if !locked {
            self.focus(0);
        }
    }
    fn virtual_input_while_locked(&mut self, _input: &VirtualInput) -> bool {
        self.allows
    }
}

/// What an input method does with what it is told.
#[derive(Default)]
struct Engine {
    manager: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    method: Option<zwp_input_method_v2::ZwpInputMethodV2>,
    grab: Option<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2>,
    keyboard: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    /// It has one virtual keyboard for good.
    keeps_keyboard: bool,
    keymap: Option<Vec<u8>>,
    /// Its virtual keyboard has the keymap.
    is_ready: bool,
    /// The key that it writes something of its own for.
    composes: Option<u32>,
    activated: bool,
    deactivated: bool,
    done: u32,
    down: BTreeSet<u32>,
    /// Keys that it could do nothing with.
    lost: usize,
    /// It is slow, and has not sent these on yet.
    is_slow: bool,
    late: Vec<(u32, u32)>,
}

impl Engine {
    fn make_keyboard(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<Log>) {
        let manager = self.manager.as_ref().expect("the manager");
        self.keyboard = Some(manager.create_virtual_keyboard(seat, qh, ()));
        self.is_ready = false;
    }

    fn give_keymap(&mut self) {
        if let (Some(keyboard), Some(keymap)) = (&self.keyboard, &self.keymap) {
            send_keymap(keyboard, keymap);
            self.is_ready = true;
        }
    }

    fn send(&mut self, keycode: u32, state: u32) {
        let Some(keyboard) = self.keyboard.as_ref().filter(|_| self.is_ready) else {
            self.lost += 1;
            return;
        };
        keyboard.key(1, keycode, state);
        if state == 1 {
            self.down.insert(keycode);
        } else {
            self.down.remove(&keycode);
        }
    }

    fn key(&mut self, keycode: u32, state: u32) {
        if self.keymap.is_none() {
            self.lost += 1;
        } else if self.composes == Some(keycode) {
            if state == 1 {
                let method = self.method.as_ref().expect("a method");
                method.commit_string("written".into());
                method.commit(self.done);
            }
        } else if self.is_slow {
            self.late.push((keycode, state));
        } else {
            self.send(keycode, state);
        }
    }

    fn all_told(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<Log>) {
        self.done += 1;
        if std::mem::take(&mut self.deactivated) {
            if let Some(grab) = self.grab.take() {
                grab.release();
            }
            for keycode in std::mem::take(&mut self.down) {
                self.send(keycode, 0);
            }
            if !self.keeps_keyboard
                && let Some(keyboard) = self.keyboard.take()
            {
                keyboard.destroy();
            }
        }
        if std::mem::take(&mut self.activated) {
            if !self.keeps_keyboard {
                if let Some(keyboard) = self.keyboard.take() {
                    keyboard.destroy();
                }
                self.make_keyboard(seat, qh);
            }
            if let Some(grab) = self.grab.take() {
                grab.release();
            }
            let method = self.method.as_ref().expect("a method");
            self.grab = Some(method.grab_keyboard(qh, ()));
        }
    }
}

fn send_keymap(keyboard: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1, keymap: &[u8]) {
    let path = common::shm_path_for("input-method-keys-map");
    let mut file = common::create_shm_backing(&path, keymap.len() as u64);
    let _ = std::fs::remove_file(&path);
    file.write_all(keymap).expect("write");
    let format = wl_keyboard::KeymapFormat::XkbV1 as u32;
    keyboard.keymap(format, file.as_fd(), keymap.len() as u32);
}

/// What a client was told, in short: `+30` and `-30` for a key, `^1` for the
/// modifiers, `focus [30]` and `leave` for the focus, `real`, `theirs` and `none` for
/// a keymap, each time, and `field written` for what an input method wrote.
#[derive(Default)]
struct Log {
    lines: Vec<String>,
    modifiers: Option<String>,
    seat: Option<wl_seat::WlSeat>,
    engine: Engine,
    field: Option<zwp_text_input_v3::ZwpTextInputV3>,
    locked: bool,
}

impl Log {
    /// Returns the keymap, if it is one.
    fn keymap(
        &mut self,
        format: WEnum<wl_keyboard::KeymapFormat>,
        fd: OwnedFd,
        size: u32,
    ) -> Option<Vec<u8>> {
        if format != WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
            self.lines.push("none".into());
            return None;
        }
        let mut text = vec![0; size as usize];
        // Every client has the same open file.
        let file = std::fs::File::from(fd);
        file.read_exact_at(&mut text, 0).expect("a keymap");
        let theirs = String::from_utf8_lossy(&text).contains("\"theirs\"");
        self.lines
            .push(if theirs { "theirs" } else { "real" }.into());
        Some(text)
    }

    /// Only when they are others.
    fn modifiers(&mut self, depressed: u32) {
        let line = format!("^{depressed}");
        if self.modifiers.as_ref() != Some(&line) {
            self.lines.push(line.clone());
            self.modifiers = Some(line);
        }
    }

    fn key(&mut self, keycode: u32, pressed: bool) {
        let sign = if pressed { '+' } else { '-' };
        self.lines.push(format!("{sign}{keycode}"));
    }
}

struct Client {
    queue: EventQueue<Log>,
    globals: GlobalList,
    seat: wl_seat::WlSeat,
    log: Log,
}

impl Client {
    fn connect(path: &Path) -> Self {
        let connection = Connection::from_socket(common::connect_socket(path)).expect("connection");
        let (globals, queue) = registry_queue_init::<Log>(&connection).expect("globals");
        let seat: wl_seat::WlSeat = globals.bind(&queue.handle(), 1..=5, ()).expect("wl_seat");
        let log = Log {
            seat: Some(seat.clone()),
            ..Log::default()
        };
        Self {
            queue,
            globals,
            seat,
            log,
        }
    }

    fn sync(&mut self) {
        self.queue.roundtrip(&mut self.log).expect("roundtrip");
    }

    fn told(&mut self) -> Vec<String> {
        self.sync();
        std::mem::take(&mut self.log.lines)
    }

    fn open_window(&mut self) {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor =
            self.globals.bind(&qh, 1..=4, ()).expect("compositor");
        let shell: xdg_wm_base::XdgWmBase = self.globals.bind(&qh, 1..=1, ()).expect("xdg");
        let shm: wl_shm::WlShm = self.globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        let surface = compositor.create_surface(&qh, ());
        shell
            .get_xdg_surface(&surface, &qh, ())
            .get_toplevel(&qh, ());
        surface.commit();
        self.sync();
        self.sync();
        let path = common::shm_path_for("input-method-keys");
        let file = common::create_shm_backing(&path, 64 * 64 * 4);
        let _ = std::fs::remove_file(&path);
        let pool = shm.create_pool(file.as_fd(), 64 * 64 * 4, &qh, ());
        let buffer = pool.create_buffer(0, 64, 64, 256, wl_shm::Format::Argb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        self.seat.get_keyboard(&qh, ());
        self.sync();
    }

    /// Have the text field of the window get the focus.
    fn enter_field(&mut self) {
        let qh = self.queue.handle();
        if self.log.field.is_none() {
            let manager: zwp_text_input_manager_v3::ZwpTextInputManagerV3 =
                self.globals.bind(&qh, 1..=1, ()).expect("text inputs");
            self.log.field = Some(manager.get_text_input(&self.seat, &qh, ()));
            self.sync();
        }
        let field = self.log.field.as_ref().expect("a field");
        field.enable();
        field.commit();
        self.sync();
    }

    fn leave_field(&mut self) {
        let field = self.log.field.as_ref().expect("a field");
        field.disable();
        field.commit();
        self.sync();
    }

    fn keyboards(&self) -> zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 {
        let qh = self.queue.handle();
        self.globals.bind(&qh, 1..=1, ()).expect("keyboards")
    }

    /// Be an input method.
    fn become_engine(&mut self) {
        let qh = self.queue.handle();
        let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 =
            self.globals.bind(&qh, 1..=1, ()).expect("methods");
        self.log.engine.manager = Some(self.keyboards());
        self.log.engine.method = Some(manager.get_input_method(&self.seat, &qh, ()));
        self.sync();
    }

    /// Get a keyboard with a keymap of its own.
    fn keyboard(&mut self) -> Keyboard {
        let qh = self.queue.handle();
        let keyboard = Keyboard(
            self.keyboards()
                .create_virtual_keyboard(&self.seat, &qh, ()),
        );
        let keymap = [KEYMAP.as_bytes(), &[0]].concat();
        send_keymap(&keyboard.0, &keymap);
        self.sync();
        keyboard
    }

    fn lock(&mut self) -> ext_session_lock_v1::ExtSessionLockV1 {
        let qh = self.queue.handle();
        let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
            self.globals.bind(&qh, 1..=1, ()).expect("session lock");
        let lock = manager.lock(&qh, ());
        let deadline = Instant::now() + LONG;
        while !self.log.locked {
            assert!(Instant::now() < deadline, "never told");
            std::thread::sleep(Duration::from_millis(1));
            self.sync();
        }
        lock
    }
}

struct Keyboard(zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

impl Keyboard {
    fn tap(&self, keycode: u32) {
        self.0.key(1, keycode, 1);
        self.0.key(1, keycode, 0);
    }
}

/// A compositor with a window that has the focus, and an input method.
struct Stage {
    path: PathBuf,
    commands: Sender<Command>,
    wake: UnixStream,
    window: Client,
    engine: Client,
}

impl Stage {
    /// Run this in a handler of the compositor.
    fn run<T: Send + 'static>(
        &mut self,
        command: impl FnOnce(&mut App) -> T + Send + 'static,
    ) -> T {
        run(&self.commands, &mut self.wake, command)
    }

    /// Until everybody has done what is to be done about what came.
    fn settle(&mut self) {
        for _ in 0..4 {
            self.window.sync();
            self.engine.sync();
        }
        self.window.sync();
    }

    fn key(&mut self, keycode: u32, pressed: bool) {
        self.key_of(0, keycode, pressed);
    }

    fn key_of(&mut self, keyboard: usize, keycode: u32, pressed: bool) {
        self.run(move |app| app.key_of(keyboard, keycode, pressed));
        self.settle();
    }

    fn tap(&mut self, keycode: u32) {
        self.key(keycode, true);
        self.key(keycode, false);
    }

    fn heard(&mut self) -> Vec<String> {
        self.run(|app| std::mem::take(&mut app.heard))
    }

    /// What the window was told since the last time.
    fn told(&mut self) -> Vec<String> {
        self.settle();
        self.window.told()
    }

    /// What the input method was told by its grab.
    fn grabbed(&mut self) -> Vec<String> {
        self.settle();
        self.engine.told()
    }

    /// Have the text field of the window get the focus.
    fn enter_field(&mut self) {
        self.window.enter_field();
        self.settle();
    }

    fn forget(&mut self) {
        self.told();
        self.grabbed();
        self.heard();
    }
}

fn run<T: Send + 'static>(
    commands: &Sender<Command>,
    wake: &mut UnixStream,
    command: impl FnOnce(&mut App) -> T + Send + 'static,
) -> T {
    let (answer, answers) = channel();
    let command: Command = Box::new(move |app| {
        let _ = answer.send(command(app));
    });
    commands.send(command).expect("send");
    wake.write_all(&[1]).expect("wake");
    answers.recv_timeout(LONG).expect("an answer")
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
    let socket = display.add_socket_auto().expect("socket");
    let path = dir.join(socket);
    let (commands, receiver) = channel();
    let (mut wake, woken) = UnixStream::pair().expect("a pair of sockets");
    let fd = woken.try_clone().expect("clone");
    runtime.add_fd(fd.into(), Interest::READABLE);
    let thread = ClientThread::spawn(&path.clone(), move || {
        // Until the backend has started there is no output.
        run(&commands, &mut wake, App::plug_in);
        let mut window = Client::connect(&path);
        window.open_window();
        run(&commands, &mut wake, |app| app.focus(0));
        let mut engine = Client::connect(&path);
        engine.become_engine();
        let mut stage = Stage {
            path,
            commands,
            wake,
            window,
            engine,
        };
        assert_eq!(stage.told(), ["real", "focus []", "^0"]);
        body(&mut stage);
    });
    let mut app = App {
        runtime: runtime.clone(),
        commands: receiver,
        wake: woken,
        windows: Vec::new(),
        keyboards: Vec::new(),
        heard: Vec::new(),
        shortcut: None,
        allows: false,
        done: false,
    };
    backend
        .run_all(&display, &mut app, &runtime, Until::Stop)
        .expect("run");
    while !app.keyboards.is_empty() {
        app.unplug();
    }
    thread.join().expect("client");
}

/// A virtual keyboard has no keymap at first, and was the seat's at once. So the input
/// method, which has one by the time that it grabs, was told that there is none.
// Mutation check: make it the seat's as it is made.
#[test]
fn an_input_method_is_told_the_keymap_that_is_typed_with() {
    with_stage(|stage| {
        stage.enter_field();
        assert_eq!(stage.grabbed(), ["real", "^0"]);
        assert_eq!(stage.engine.log.engine.lost, 0);
        // The program does not hear of a keymap, as it is the same.
        assert_eq!(stage.told(), [""; 0]);
    });
}

/// Each key gets to the program once, by way of the input method, with its modifiers.
// Mutation check: give the keys of its own keyboard to its grab as well.
#[test]
fn what_an_input_method_sends_on_gets_to_the_program() {
    for keeps_keyboard in [false, true] {
        with_stage(move |stage| {
            if keeps_keyboard {
                let qh = stage.engine.queue.handle();
                let engine = &mut stage.engine.log.engine;
                engine.keeps_keyboard = true;
                engine.make_keyboard(&stage.engine.seat, &qh);
            }
            // The second time as the first.
            for _ in 0..2 {
                stage.enter_field();
                stage.forget();
                stage.tap(A);
                stage.key(SHIFT, true);
                stage.tap(B);
                stage.key(SHIFT, false);
                let all = ["+30", "-30", "+42", "^1", "+48", "-48", "-42", "^0"];
                assert_eq!(stage.told(), all);
                assert_eq!(stage.grabbed(), all);
                assert_eq!(
                    stage.heard(),
                    ["+30", "-30", "+42", "^+48", "^-48", "^-42"],
                    "once each"
                );
                stage.window.leave_field();
                stage.settle();
                assert_eq!(stage.told(), [""; 0]);
                stage.tap(C);
                assert_eq!(stage.told(), ["+46", "-46"], "without it");
                stage.forget();
            }
        });
    }
}

#[test]
fn what_an_input_method_uses_does_not_get_to_the_program() {
    with_stage(|stage| {
        stage.engine.log.engine.composes = Some(A);
        stage.enter_field();
        stage.forget();
        stage.tap(A);
        stage.tap(B);
        assert_eq!(stage.told(), ["field written", "+48", "-48"]);
    });
}

/// It repeats a key by itself, by letting go of it and pressing it again.
#[test]
fn an_input_method_can_repeat_a_key() {
    with_stage(|stage| {
        stage.enter_field();
        stage.forget();
        stage.key(A, true);
        for _ in 0..2 {
            stage.engine.log.engine.send(A, 0);
            stage.engine.log.engine.send(A, 1);
        }
        stage.key(A, false);
        assert_eq!(stage.told(), ["+30", "-30", "+30", "-30", "+30", "-30"]);
        assert_eq!(stage.grabbed(), ["+30", "-30"]);
        assert_eq!(stage.heard(), ["+30", "-30"]);
    });
}

/// What is a shortcut does not get as far as the input method. One that it sends on is
/// none.
// Mutation check: call the handler for what it sends on.
#[test]
fn a_shortcut_comes_before_the_input_method() {
    with_stage(|stage| {
        stage.enter_field();
        stage.forget();
        stage.run(|app| app.shortcut = Some(B));
        stage.key(B, true);
        assert_eq!(stage.grabbed(), [""; 0]);
        stage.engine.log.engine.send(B, 1);
        stage.engine.log.engine.send(B, 0);
        assert_eq!(stage.told(), ["+48", "-48"]);
        assert_eq!(stage.heard(), ["+48"]);

        // One of another client is as good as the user's.
        let mut typist = Client::connect(&stage.path);
        let keyboard = typist.keyboard();
        keyboard.tap(B);
        typist.sync();
        assert_eq!(stage.heard(), ["+48", "-48"]);
        assert_eq!(stage.engine.log.engine.lost, 0);
    });
}

/// It goes with its virtual keyboard while a key and a modifier are down.
// Mutation check: make its keyboard the seat's as it is made.
#[test]
fn an_input_method_that_dies_leaves_no_key_down() {
    with_stage(|stage| {
        stage.enter_field();
        stage.key(SHIFT, true);
        stage.key(A, true);
        assert_eq!(stage.told(), ["+42", "^1", "+30"]);
        stage.engine = Client::connect(&stage.path);
        let told = stage.told();
        assert!(told.contains(&"-30".into()), "{told:?}");
        assert!(told.contains(&"-42".into()), "{told:?}");
        // The user still has that one down.
        assert_eq!(stage.window.log.modifiers.as_deref(), Some("^1"));
        stage.key(SHIFT, false);
        assert_eq!(stage.window.log.modifiers.as_deref(), Some("^0"));
        stage.forget();
        stage.key(A, false);
        stage.forget();
        stage.tap(B);
        assert_eq!(stage.told(), ["+48", "-48"]);
        assert_eq!(stage.heard(), ["+48", "-48"]);
    });
}

/// The focus goes to another window, which is told of a key as down that the input
/// method lets go of later.
#[test]
fn a_key_that_is_down_as_the_focus_goes_is_let_go_of() {
    with_stage(|stage| {
        let mut other = Client::connect(&stage.path);
        other.open_window();
        stage.enter_field();
        stage.key(A, true);
        stage.forget();
        other.told();
        stage.run(|app| app.focus(1));
        assert_eq!(other.told(), ["focus [30]", "^0"]);
        stage.settle();
        assert_eq!(other.told(), ["-30"]);
        assert_eq!(stage.heard(), [""; 0], "it is still down");
        stage.key(A, false);
        assert_eq!(stage.heard(), ["-30"]);
        other.told();
        stage.tap(B);
        assert_eq!(other.told(), ["+48", "-48"]);
    });
}

/// A virtual keyboard that never gets a keymap is in nobody's way. It does not take the
/// place of one that goes either.
// Mutation check: let it.
#[test]
fn a_keyboard_without_a_keymap_changes_nothing() {
    with_stage(|stage| {
        let mut typist = Client::connect(&stage.path);
        let qh = typist.queue.handle();
        let keyboard = typist
            .keyboards()
            .create_virtual_keyboard(&typist.seat, &qh, ());
        typist.sync();
        stage.tap(A);
        assert_eq!(stage.told(), ["+30", "-30"]);
        stage.enter_field();
        assert_eq!(stage.grabbed(), ["real", "^0"]);
        stage.tap(A);
        assert_eq!(stage.told(), ["+30", "-30"]);
        stage.run(App::plug_in);
        stage.run(App::unplug);
        assert!(!stage.told().contains(&"none".into()));
        assert!(!stage.grabbed().contains(&"none".into()));
        stage.tap(A);
        assert_eq!(stage.told(), ["+30", "-30"]);
        keyboard.destroy();
        typist.sync();
        stage.tap(A);
        assert_eq!(stage.told(), ["+30", "-30"]);
    });
}

/// Another program types, with a keymap of its own. The input method has that as well,
/// and so has the program that is typed in, by both ways.
// Mutation check: have the seat and the grab keep their keyboard.
#[test]
fn what_others_type_is_read_by_their_keymap() {
    with_stage(|stage| {
        let mut typist = Client::connect(&stage.path);
        let keyboard = typist.keyboard();
        for _ in 0..2 {
            keyboard.tap(A);
            typist.sync();
            assert!(stage.told().ends_with(&["+30".into(), "-30".into()]));
            stage.tap(B);
            assert_eq!(stage.told(), ["real", "+48", "-48"]);
            keyboard.tap(A);
            typist.sync();
            assert_eq!(stage.told(), ["theirs", "+30", "-30"]);
        }

        stage.tap(B);
        stage.enter_field();
        stage.forget();
        for _ in 0..2 {
            keyboard.tap(A);
            typist.sync();
            // From the second time on the input method's keyboard is the seat's. That has
            // a new keymap first, and then the one that others have with the same text.
            let mut told = stage.told();
            told.dedup();
            assert_eq!(told, ["theirs", "+30", "-30"]);
            assert_eq!(stage.grabbed(), ["theirs", "+30", "-30"]);
            stage.tap(B);
            stage.tap(C);
            let mut told = stage.told();
            told.dedup();
            assert_eq!(told, ["real", "+48", "-48", "+46", "-46"]);
            assert_eq!(stage.grabbed(), ["real", "+48", "-48", "+46", "-46"]);
        }
    });
}

/// Only one input method can be there. What another one types goes to it like that of
/// any program.
#[test]
fn a_second_input_method_is_no_different_from_other_programs() {
    with_stage(|stage| {
        let mut second = Client::connect(&stage.path);
        second.become_engine();
        stage.enter_field();
        let keyboard = second.keyboard();
        stage.forget();
        keyboard.tap(A);
        second.sync();
        let told = stage.grabbed();
        assert!(told.ends_with(&["+30".into(), "-30".into()]), "{told:?}");
        let told = stage.told();
        assert!(told.ends_with(&["+30".into(), "-30".into()]), "{told:?}");
        assert_eq!(second.told(), [""; 0]);
    });
}

/// While the session is locked it is told of no key, and sends none on, also if virtual
/// keyboards count there.
#[test]
fn an_input_method_does_nothing_while_the_session_is_locked() {
    for allows in [false, true] {
        with_stage(move |stage| {
            stage.run(move |app| app.allows = allows);
            stage.enter_field();
            stage.engine.log.engine.is_slow = true;
            stage.key(A, true);
            stage.engine.log.engine.is_slow = false;
            stage.engine.log.engine.send(C, 1);
            stage.settle();
            stage.forget();
            let mut locker = Client::connect(&stage.path);
            let lock = locker.lock();
            // It is told that all is let go of, with the focus.
            stage.settle();
            assert!(!stage.heard().contains(&"-46".into()), "of the press");
            stage.forget();
            stage.key(A, false);
            stage.tap(B);
            assert_eq!(stage.grabbed(), [""; 0]);
            assert_eq!(stage.told(), [""; 0]);
            assert_eq!(stage.heard(), ["-30", "+48", "-48"]);
            lock.unlock_and_destroy();
            locker.sync();
            // As after a focus that has left.
            stage.window.leave_field();
            stage.enter_field();
            stage.forget();
            stage.tap(B);
            assert_eq!(stage.grabbed(), ["+48", "-48"]);
            assert_eq!(stage.told(), ["+48", "-48"]);
            assert_eq!(stage.heard(), ["+48", "-48"]);
        });
    }
}

/// What was typed before a hold is not of it, though the input method takes a while to
/// send it on. Nor does the hold end as its keyboard goes.
// Mutation checks: hold it back; end the hold.
#[test]
fn a_hold_does_not_keep_what_was_typed_before_it() {
    with_stage(|stage| {
        stage.enter_field();
        stage.forget();
        stage.engine.log.engine.is_slow = true;
        stage.key(A, true);
        stage.run(|app| app.runtime.hold_keys(LONG).expect("a hold"));
        stage.key(B, true);
        assert_eq!(stage.told(), [""; 0]);
        stage.engine.log.engine.is_slow = false;
        for (keycode, state) in std::mem::take(&mut stage.engine.log.engine.late) {
            stage.engine.log.engine.send(keycode, state);
        }
        stage.key(A, false);
        assert_eq!(stage.told(), ["+30", "-30"]);
        stage.window.leave_field();
        stage.settle();
        let sent = stage.run(|app| app.runtime.send_held_keys(app.windows[0]));
        assert_eq!(sent, Some(1));
        stage.key(B, false);
        assert_eq!(stage.told(), ["+48", "-48"]);
    });
}

/// As with one keyboard. Those of the last one that was plugged in used to count for
/// all, which has none down.
// Mutation check: read a key by its own keyboard only.
#[test]
fn a_modifier_on_one_keyboard_goes_for_the_others() {
    with_stage(|stage| {
        stage.run(App::plug_in);
        stage.tap(A);
        stage.forget();
        for in_field in [false, true] {
            if in_field {
                stage.enter_field();
                stage.forget();
            }
            for (first, second) in [(0, 1), (1, 0)] {
                stage.key_of(first, SHIFT, true);
                stage.key_of(first, A, true);
                stage.key_of(first, A, false);
                stage.key_of(second, B, true);
                stage.key_of(second, B, false);
                stage.key_of(first, SHIFT, false);
                stage.key_of(second, C, true);
                stage.key_of(second, C, false);
                assert_eq!(
                    stage.told(),
                    [
                        "+42", "^1", "+30", "-30", "+48", "-48", "-42", "^0", "+46", "-46"
                    ]
                );
                assert_eq!(
                    stage.heard(),
                    ["+42", "^+30", "^-30", "^+48", "^-48", "^-42", "+46", "-46"]
                );
            }
        }
        // One goes while the input method has the other.
        stage.grabbed();
        stage.run(App::unplug);
        stage.tap(A);
        assert_eq!(stage.told(), ["+30", "-30"]);
        let told = stage.grabbed();
        assert!(told.ends_with(&["+30".into(), "-30".into()]), "{told:?}");
        assert!(!told.contains(&"none".into()), "{told:?}");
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
            wl_keyboard::Event::Keymap { format, fd, size } => {
                log.keymap(format, fd, size);
            }
            wl_keyboard::Event::Enter { keys, .. } => {
                let keys: Vec<u32> = keys
                    .as_chunks()
                    .0
                    .iter()
                    .map(|key| u32::from_ne_bytes(*key))
                    .collect();
                log.lines.push(format!("focus {keys:?}"));
            }
            wl_keyboard::Event::Leave { .. } => log.lines.push("leave".into()),
            wl_keyboard::Event::Key { key, state, .. } => {
                log.key(key, state == WEnum::Value(wl_keyboard::KeyState::Pressed));
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => log.modifiers(mods_depressed),
            _ => {}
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
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_v2::Event::Activate => log.engine.activated = true,
            zwp_input_method_v2::Event::Deactivate => log.engine.deactivated = true,
            zwp_input_method_v2::Event::Done => {
                let seat = log.seat.clone().expect("a seat");
                log.engine.all_told(&seat, qh);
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
            zwp_input_method_keyboard_grab_v2::Event::Keymap { format, fd, size } => {
                let keymap = log.keymap(format, fd, size);
                let engine = &mut log.engine;
                if keymap.is_some() && (engine.keymap != keymap || !engine.is_ready) {
                    engine.keymap = keymap;
                    engine.give_keymap();
                }
            }
            zwp_input_method_keyboard_grab_v2::Event::Key { key, state, .. } => {
                let pressed = state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                log.key(key, pressed);
                log.engine.key(key, u32::from(pressed));
            }
            zwp_input_method_keyboard_grab_v2::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                log.modifiers(mods_depressed);
                if let Some(keyboard) = log.engine.keyboard.as_ref().filter(|_| log.engine.is_ready)
                {
                    keyboard.modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for Log {
    fn event(
        log: &mut Self,
        _: &zwp_text_input_v3::ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_text_input_v3::Event::CommitString { text } = event {
            let text = text.unwrap_or_default();
            log.lines.push(format!("field {text}"));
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

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for Log {
    fn event(
        log: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        log.locked |= matches!(event, ext_session_lock_v1::Event::Locked);
    }
}

delegate_noop!(Log: ignore wl_seat::WlSeat);
delegate_noop!(Log: ignore wl_buffer::WlBuffer);
delegate_noop!(Log: ignore wl_shm::WlShm);
delegate_noop!(Log: ignore wl_surface::WlSurface);
delegate_noop!(Log: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Log: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Log: wl_compositor::WlCompositor);
delegate_noop!(Log: wl_shm_pool::WlShmPool);
delegate_noop!(Log: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(Log: zwp_input_method_manager_v2::ZwpInputMethodManagerV2);
delegate_noop!(Log: zwp_text_input_manager_v3::ZwpTextInputManagerV3);
delegate_noop!(Log: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Log: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
