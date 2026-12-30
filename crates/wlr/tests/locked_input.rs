//! What keyboards and pointers that clients bring along can do while the session is
//! locked, whether an input method writes or reads anything there, whether it can be
//! idle then or at other times, and what a locker that may not unlock can.
//!
//! The clients are real ones, on a thread of their own, and log what they are told.
//! What nobody brought along is a `wlr_keyboard` that the test makes itself and has
//! the headless backend announce.

mod common;

use std::cell::OnceCell;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use common::client::ClientThread;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1, ext_idle_notifier_v1,
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1, zwp_idle_inhibitor_v1,
};
use wayland_protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1, wp_security_context_v1,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2, zwp_input_method_manager_v2, zwp_input_method_v2,
    zwp_input_popup_surface_v2,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};
use wlr::{
    Anchor, AxisSource, Backend, Display, Interest, KeyEvent, LayerSurface, LayerSurfaceId, Output,
    PointerAxis, PopupParent, Readiness, Runtime, SourceId, Toplevel, ToplevelId, Until,
    VirtualDevice, VirtualInput, VirtualKeyboardId,
};
use wlr_sys as sys;

const LONG: Duration = Duration::from_secs(20);
const IDLE: Duration = Duration::from_millis(100);

const A: u32 = 30;
const B: u32 = 48;
const C: u32 = 46;
const SHIFT: u32 = 42;
const LEFT: u32 = 0x110;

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
    window: Option<ToplevelId>,
    /// Those that nobody brought along.
    keyboards: Vec<*mut sys::wlr_keyboard>,
    /// The app whose devices count.
    allowed: Option<&'static str>,
    asked: Vec<VirtualInput>,
    may_unlock: bool,
    /// Whether what an input method shows was placed, on the lock screen and below.
    placed: Vec<[bool; 2]>,
    /// What the handler was called for.
    heard: Vec<String>,
    /// The last panel, and what each of its commits says of it.
    panel: Option<LayerSurfaceId>,
    panels: Vec<String>,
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

    fn key(&mut self, keycode: u32, pressed: bool) {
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
        let keyboard = *self.keyboards.last().expect("one");
        // SAFETY: it is live.
        unsafe { sys::wlr_keyboard_notify_key(keyboard, &raw mut event) };
    }

    fn focus_window(&self) {
        if let Some(window) = self.window {
            self.runtime.focus_toplevel_keyboard(window);
        }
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
        self.window = Some(toplevel.id());
    }
    fn layer_surface_commit(&mut self, surface: &LayerSurface<'_>) {
        self.runtime.configure_layer_surface(surface.id(), 64, 64);
        self.panel = Some(surface.id());
        let (width, height) = surface.desired_size();
        let Anchor {
            top,
            bottom,
            left,
            right,
        } = surface.anchor();
        let anchor = [(top, 't'), (bottom, 'b'), (left, 'l'), (right, 'r')];
        let anchor: String = anchor
            .iter()
            .filter(|side| side.0)
            .map(|side| side.1)
            .collect();
        let margin = surface.margin();
        let (zone, keyboard) = (surface.exclusive_zone(), surface.keyboard_interactive());
        self.panels.push(format!(
            "{width}x{height} at {anchor} zone {zone} margin {} {} {} {} keyboard {keyboard} \
             {:?} edge {:?}",
            margin.top,
            margin.right,
            margin.bottom,
            margin.left,
            surface.layer(),
            surface
                .exclusive_edge()
                .map(|edge| (edge.top, edge.bottom, edge.left, edge.right)),
        ));
    }
    fn layer_surface_destroyed(&mut self, id: LayerSurfaceId) {
        if self.panel == Some(id) {
            self.panels.push("gone".into());
        }
    }
}
impl wlr::SeatHandler for App {
    fn key(&mut self, event: &KeyEvent<'_>) -> bool {
        let sign = if event.pressed() { '+' } else { '-' };
        self.heard.push(format!("{sign}{}", event.keycode()));
        false
    }
    fn pointer_motion(&mut self, _x: f64, _y: f64, _time_msec: u32) {
        self.heard.push("motion".into());
    }
    fn pointer_button(&mut self, _x: f64, _y: f64, button: u32, pressed: bool, _time: u32) {
        let sign = if pressed { '+' } else { '-' };
        self.heard.push(format!("button{sign}{button}"));
    }
    fn pointer_axis(
        &mut self,
        _x: f64,
        _y: f64,
        _axis: PointerAxis,
        _delta: f64,
        _delta_discrete: i32,
        _source: AxisSource,
        _time_msec: u32,
    ) {
        self.heard.push("axis".into());
    }
    fn new_popup_surface(&mut self, popup: wlr::InputPopupSurfaceId) {
        let bands = [wlr::Band::Lock, wlr::Band::Top];
        let placed = bands.map(|band| self.runtime.add_input_popup_in_band(popup, band).is_some());
        self.placed.push(placed);
    }
    fn virtual_keyboard_created(&mut self, _id: VirtualKeyboardId) {
        self.heard.push("new".into());
    }
    fn session_lock_requested(&mut self, _request: &wlr::SessionLockRequest) -> bool {
        true
    }
    fn session_unlock_requested(&mut self) -> bool {
        assert!(self.runtime.is_session_locked(), "asked first");
        self.heard.push("unlock?".into());
        self.may_unlock
    }
    fn session_lock_changed(&mut self, locked: bool) {
        self.heard
            .push(if locked { "locked" } else { "unlocked" }.into());
        if !locked {
            self.focus_window();
        }
    }
    fn virtual_input_while_locked(&mut self, input: &VirtualInput) -> bool {
        self.asked.push(input.clone());
        let context = input.security_context();
        let app = context.and_then(|context| context.app_id());
        app.is_some() && app == self.allowed
    }
}

/// What a client was told, in short: `+30` and `-30` for a key, `^1` for the
/// modifiers, `lock [30]` and `leave` for the focus, `theirs` and `real` for the
/// keymap, what begins with `p` for the pointer, `field` for what a text field is
/// told and `im` for an input method.
#[derive(Default)]
struct Log {
    name: &'static str,
    lines: Vec<String>,
    modifiers: Option<String>,
    /// How often it was told of modifiers, others or not.
    told_modifiers: usize,
    keymap: Option<&'static str>,
    capabilities: Vec<u32>,
    listens: bool,
    has_keyboard: bool,
    has_pointer: bool,
    configured: Option<(u32, i32, i32)>,
    /// How often an input method was told all of something.
    done: u32,
    locked: bool,
    /// What a popup of it is told.
    popup: Vec<String>,
}

impl Log {
    /// What the seat has, as soon as it does.
    fn take_devices(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<Self>) {
        let has = self.capabilities.last().copied().unwrap_or(0);
        let has = |what: wl_seat::Capability| has & what.bits() != 0;
        if self.listens && !self.has_keyboard && has(wl_seat::Capability::Keyboard) {
            seat.get_keyboard(qh, ());
            self.has_keyboard = true;
        }
        if self.listens && !self.has_pointer && has(wl_seat::Capability::Pointer) {
            seat.get_pointer(qh, ());
            self.has_pointer = true;
        }
    }

    /// Only when it is another.
    fn keymap(&mut self, fd: OwnedFd, size: u32) {
        let mut text = vec![0; size as usize];
        // Every client has the same open file.
        let file = std::fs::File::from(fd);
        file.read_exact_at(&mut text, 0).expect("a keymap");
        let theirs = String::from_utf8_lossy(&text).contains("\"theirs\"");
        let keymap = if theirs { "theirs" } else { "real" };
        if self.keymap.replace(keymap) != Some(keymap) {
            self.lines.push(keymap.into());
        }
    }

    /// Modifiers only when they are others.
    fn modifiers(&mut self, line: String) {
        if self.modifiers.as_ref() != Some(&line) {
            self.lines.push(line.clone());
            self.modifiers = Some(line);
        }
    }
}

struct Client {
    connection: Connection,
    /// The same, for what the library does not send.
    socket: UnixStream,
    queue: EventQueue<Log>,
    globals: GlobalList,
    seat: wl_seat::WlSeat,
    /// One for all, as popups of another one's surfaces are not allowed.
    shell: OnceCell<xdg_wm_base::XdgWmBase>,
    log: Log,
    /// Its lock screen keeps the session from being idle.
    inhibits: bool,
    /// What does so on it, and what that is on.
    inhibiting: Option<wl_surface::WlSurface>,
    below: Option<wl_surface::WlSurface>,
    /// It has one.
    shows: bool,
    /// The last of its lock screen's.
    lock_surface: Option<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1>,
}

impl Client {
    fn connect(path: &Path, name: &'static str) -> Self {
        let stream = common::connect_socket(path);
        let socket = stream.try_clone().expect("clone");
        let connection = Connection::from_socket(stream).expect("connection");
        let (globals, queue) = registry_queue_init::<Log>(&connection).expect("globals");
        let qh = queue.handle();
        let mut client = Self {
            connection,
            socket,
            seat: globals.bind(&qh, 1..=5, ()).expect("wl_seat"),
            queue,
            globals,
            shell: OnceCell::new(),
            log: Log {
                name,
                ..Log::default()
            },
            inhibits: false,
            inhibiting: None,
            below: None,
            shows: true,
            lock_surface: None,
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

    fn listen(&mut self) {
        self.log.listens = true;
        let qh = self.queue.handle();
        self.log.take_devices(&self.seat, &qh);
        self.sync();
    }

    fn surface(&self) -> wl_surface::WlSurface {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor =
            self.globals.bind(&qh, 1..=4, ()).expect("compositor");
        compositor.create_surface(&qh, ())
    }

    fn paint(&mut self, surface: &wl_surface::WlSurface, width: i32, height: i32) {
        let qh = self.queue.handle();
        let shm: wl_shm::WlShm = self.globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        let path = common::shm_path_for("locked-input");
        let size = width * height * 4;
        let file = common::create_shm_backing(&path, size as u64);
        let _ = std::fs::remove_file(&path);
        let pool = shm.create_pool(file.as_fd(), size, &qh, ());
        let format = wl_shm::Format::Argb8888;
        let buffer = pool.create_buffer(0, width, height, width * 4, format, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, width, height);
        surface.commit();
        self.sync();
    }

    /// Have this surface keep the session from being idle.
    fn inhibit(
        &self,
        surface: &wl_surface::WlSurface,
    ) -> zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1 {
        let qh = self.queue.handle();
        let manager: zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1 =
            self.globals.bind(&qh, 1..=1, ()).expect("inhibitors");
        manager.create_inhibitor(surface, &qh, ())
    }

    /// Be told when nobody was there for this long.
    fn watch_idle(&mut self) {
        self.watch_idle_for(IDLE);
    }

    fn watch_idle_for(&mut self, time: Duration) {
        let qh = self.queue.handle();
        let idle: ext_idle_notifier_v1::ExtIdleNotifierV1 =
            self.globals.bind(&qh, 1..=1, ()).expect("idle");
        idle.get_idle_notification(time.as_millis() as u32, &self.seat, &qh, ());
        self.sync();
    }

    /// Wait until the last that it was told is this.
    fn until(&mut self, line: &str) {
        let deadline = Instant::now() + LONG;
        while self.log.lines.last().is_none_or(|last| last != line) {
            assert!(Instant::now() < deadline, "never {line}");
            std::thread::sleep(Duration::from_millis(5));
            self.sync();
        }
        self.log.lines.clear();
    }

    fn open_window(&mut self) -> wl_surface::WlSurface {
        let surface = self.surface();
        self.window_of(&surface);
        self.show(&surface);
        surface
    }

    /// It is not mapped yet.
    fn window_of(&self, surface: &wl_surface::WlSurface) -> xdg_surface::XdgSurface {
        let window = self.xdg(surface);
        window.get_toplevel(&self.queue.handle(), ());
        window
    }

    fn shell(&self) -> &xdg_wm_base::XdgWmBase {
        self.shell.get_or_init(|| {
            let shell = self.globals.bind(&self.queue.handle(), 3..=3, ());
            shell.expect("xdg")
        })
    }

    /// By this version of the protocol. It has a size, and is not mapped yet.
    fn panel_of(
        &self,
        surface: &wl_surface::WlSurface,
        version: u32,
    ) -> zwlr_layer_surface_v1::ZwlrLayerSurfaceV1 {
        let qh = self.queue.handle();
        let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = self
            .globals
            .bind(&qh, version..=version, ())
            .expect("layer shell");
        let layer = zwlr_layer_shell_v1::Layer::Top;
        let panel = shell.get_layer_surface(surface, None, layer, "panel".into(), &qh, ());
        panel.set_size(64, 64);
        panel
    }

    /// The code of the error that ends this client, which has to be for this object.
    ///
    /// The compositor sends it and closes the connection at once. If the library sends
    /// something after that, it fails, and reads nothing any more from then on. What it
    /// was sent is there still.
    fn error_for(&mut self, object: &impl Proxy) -> u32 {
        let ended = self.queue.roundtrip(&mut self.log);
        let ended = ended.expect_err("no error");
        let (id, code) = if let Some(error) = self.connection.protocol_error() {
            (error.object_id, error.code)
        } else {
            self.unread_error()
                .unwrap_or_else(|| panic!("no protocol error, but {ended}"))
        };
        assert_eq!(id, object.id().protocol_id(), "for another object");
        code
    }

    /// The `wl_display.error` in what the library has not read: the object and the code.
    fn unread_error(&mut self) -> Option<(u32, u32)> {
        let mut unread = Vec::new();
        // To the end, as the other side has closed it.
        self.socket.read_to_end(&mut unread).expect("read");
        let word = |at: usize| {
            let bytes = unread.get(at..at + 4)?;
            Some(u32::from_ne_bytes(bytes.try_into().expect("four")))
        };
        let mut at = 0;
        // Each event has its object, then its size and its number, and what it says.
        while let (Some(object), Some(size)) = (word(at), word(at + 4)) {
            if (object, size & 0xffff) == (1, 0) {
                return Some((word(at + 8)?, word(at + 12)?));
            }
            at += (size >> 16).max(8) as usize;
        }
        None
    }

    fn xdg(&self, surface: &wl_surface::WlSurface) -> xdg_surface::XdgSurface {
        self.shell()
            .get_xdg_surface(surface, &self.queue.handle(), ())
    }

    /// Where a popup is to be.
    fn place(&self) -> xdg_positioner::XdgPositioner {
        let place = self.shell().create_positioner(&self.queue.handle(), ());
        place.set_size(64, 64);
        place.set_anchor_rect(0, 0, 1, 1);
        place
    }

    /// It is not mapped yet.
    fn popup_of(
        &self,
        surface: &xdg_surface::XdgSurface,
        parent: &xdg_surface::XdgSurface,
    ) -> xdg_popup::XdgPopup {
        surface.get_popup(Some(parent), &self.place(), &self.queue.handle(), ())
    }

    /// Map a surface that has a role, for the first time or again.
    fn show(&mut self, surface: &wl_surface::WlSurface) {
        surface.commit();
        self.sync();
        self.sync();
        self.paint(surface, 64, 64);
    }

    fn hide(&mut self, surface: &wl_surface::WlSurface) {
        surface.attach(None, 0, 0);
        surface.commit();
        self.sync();
    }

    /// A surface on this one, to be seen once this one is committed.
    fn on(&mut self, surface: &wl_surface::WlSurface) -> wl_surface::WlSurface {
        let on_it = self.surface();
        self.put_on(&on_it, surface);
        self.paint(&on_it, 16, 16);
        on_it
    }

    fn put_on(&self, on_it: &wl_surface::WlSurface, surface: &wl_surface::WlSurface) {
        let qh = self.queue.handle();
        let compositor: wl_subcompositor::WlSubcompositor =
            self.globals.bind(&qh, 1..=1, ()).expect("subsurfaces");
        compositor.get_subsurface(on_it, surface, &qh, ());
    }

    /// Lock the session, and wait until it is.
    fn lock(&mut self) -> ext_session_lock_v1::ExtSessionLockV1 {
        let qh = self.queue.handle();
        let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
            self.globals.bind(&qh, 1..=1, ()).expect("session lock");
        let output: wl_output::WlOutput = self.globals.bind(&qh, 1..=1, ()).expect("an output");
        let lock = manager.lock(&qh, ());
        if self.shows {
            let surface = self.surface();
            if self.inhibits {
                // On what is on it, which is the same.
                let on_it = self.on(&surface);
                self.inhibit(&on_it);
                self.inhibiting = Some(on_it);
                self.below = Some(surface.clone());
            }
            self.lock_surface = Some(lock.get_lock_surface(&surface, &output, &qh, ()));
            self.sync();
            let (_, width, height) = self.log.configured.expect("a size");
            self.paint(&surface, width, height);
        }
        let deadline = Instant::now() + LONG;
        while !self.log.locked {
            assert!(Instant::now() < deadline, "never told");
            std::thread::sleep(Duration::from_millis(1));
            self.sync();
        }
        lock
    }

    /// A text field in what has the focus, which wants what is typed. It says what
    /// is around the cursor.
    fn field(&mut self) -> zwp_text_input_v3::ZwpTextInputV3 {
        let qh = self.queue.handle();
        let manager: zwp_text_input_manager_v3::ZwpTextInputManagerV3 =
            self.globals.bind(&qh, 1..=1, ()).expect("text inputs");
        let field = manager.get_text_input(&self.seat, &qh, ());
        self.sync();
        self.write(&field);
        field
    }

    fn write(&mut self, field: &zwp_text_input_v3::ZwpTextInputV3) {
        // As after a focus that has left.
        field.disable();
        field.commit();
        field.enable();
        field.set_surrounding_text("around".into(), 0, 0);
        field.commit();
        self.sync();
    }

    fn input_method(&mut self) -> InputMethod {
        let qh = self.queue.handle();
        let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 =
            self.globals.bind(&qh, 1..=1, ()).expect("methods");
        self.log.done = 0;
        let method = InputMethod(manager.get_input_method(&self.seat, &qh, ()));
        self.sync();
        method
    }

    fn keyboard(&mut self) -> Keyboard {
        let qh = self.queue.handle();
        let manager: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 =
            self.globals.bind(&qh, 1..=1, ()).expect("manager");
        let keyboard = Keyboard(manager.create_virtual_keyboard(&self.seat, &qh, ()));
        keyboard.keymap();
        self.sync();
        keyboard
    }

    fn pointer(&mut self) -> Pointer {
        let qh = self.queue.handle();
        let manager: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 =
            self.globals.bind(&qh, 1..=1, ()).expect("manager");
        let pointer = Pointer(manager.create_virtual_pointer(Some(&self.seat), &qh, ()));
        self.sync();
        pointer
    }

    /// Have clients that connect to the path be of this app in a sandbox. That ends
    /// with what is returned.
    fn sandbox(&mut self, app: &str) -> (PathBuf, UnixStream) {
        let qh = self.queue.handle();
        let manager: wp_security_context_manager_v1::WpSecurityContextManagerV1 =
            self.globals.bind(&qh, 1..=1, ()).expect("contexts");
        let path = common::isolated_runtime_dir().join(format!("sandbox-{app}"));
        let _ = std::fs::remove_file(&path);
        let listener: OwnedFd = UnixListener::bind(&path).expect("a socket").into();
        let (open, close) = UnixStream::pair().expect("a pair of sockets");
        let context = manager.create_listener(listener.as_fd(), close.as_fd(), &qh, ());
        context.set_sandbox_engine("org.wlr.test".into());
        context.set_app_id(app.into());
        context.commit();
        self.sync();
        (path, open)
    }
}

struct InputMethod(zwp_input_method_v2::ZwpInputMethodV2);

impl InputMethod {
    fn write(&self, client: &mut Client) {
        self.0.commit_string("written".into());
        self.0.set_preedit_string("begun".into(), 0, 0);
        self.0.commit(client.log.done);
        client.sync();
    }
}

struct Keyboard(zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

impl Keyboard {
    fn keymap(&self) {
        let path = common::shm_path_for("locked-input-map");
        let size = KEYMAP.len() as u64 + 1;
        let mut file = common::create_shm_backing(&path, size);
        let _ = std::fs::remove_file(&path);
        file.write_all(KEYMAP.as_bytes()).expect("write");
        let format = wl_keyboard::KeymapFormat::XkbV1 as u32;
        self.0.keymap(format, file.as_fd(), size as u32);
    }

    fn press(&self, keycode: u32) {
        self.0.key(1, keycode, 1);
    }

    fn release(&self, keycode: u32) {
        self.0.key(1, keycode, 0);
    }

    fn tap(&self, keycode: u32) {
        self.press(keycode);
        self.release(keycode);
    }

    fn modifiers(&self, depressed: u32) {
        self.0.modifiers(depressed, 0, 0, 0);
    }
}

struct Pointer(zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);

impl Pointer {
    fn to(&self, x: u32, y: u32) {
        self.0.motion_absolute(1, x, y, 1000, 1000);
        self.0.frame();
    }

    fn button(&self, pressed: bool) {
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        self.0.button(1, LEFT, state);
        self.0.frame();
    }

    fn everything(&self) {
        self.to(500, 500);
        self.0.motion(1, 5.0, 5.0);
        self.button(true);
        self.button(false);
        self.0.axis_source(wl_pointer::AxisSource::Wheel);
        self.0.axis(1, wl_pointer::Axis::VerticalScroll, 10.0);
        self.0.frame();
    }
}

struct Stage {
    path: PathBuf,
    commands: Sender<Command>,
    wake: UnixStream,
}

impl Stage {
    fn connect(&self, name: &'static str) -> Client {
        Client::connect(&self.path, name)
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

    /// On the real keyboard.
    fn tap(&mut self, keycode: u32) {
        self.run(move |app| {
            app.key(keycode, true);
            app.key(keycode, false);
        });
    }

    /// What the handler was called for since the last time.
    fn heard(&mut self) -> Vec<String> {
        self.run(|app| std::mem::take(&mut app.heard))
    }

    /// A client with a window, which has the focus.
    fn window(&mut self) -> Client {
        let mut client = self.connect("window");
        client.open_window();
        self.run(|app| app.focus_window());
        client.listen();
        client
    }
}

/// With idle inhibitors that count only while they can be seen.
fn with_stage(body: impl FnOnce(&mut Stage) + Send + 'static) {
    with_stage_as(Some(true), body);
}

/// As a compositor that says this of idle inhibitors, or nothing.
fn with_stage_as(by_visibility: Option<bool>, body: impl FnOnce(&mut Stage) + Send + 'static) {
    let _serial = common::headless_guard();
    common::headless_env();
    let dir = common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_xdg_shell(&display, 3).expect("xdg-shell");
    runtime
        .create_layer_shell(&display, 5)
        .expect("layer-shell");
    runtime.create_seat(&display, "seat0").expect("seat");
    runtime
        .create_virtual_keyboard_manager(&display)
        .expect("virtual keyboards");
    runtime
        .create_virtual_pointer_manager(&display)
        .expect("virtual pointers");
    runtime
        .create_security_context_manager(&display)
        .expect("security contexts");
    runtime
        .create_input_method_manager(&display)
        .expect("input methods");
    runtime
        .create_text_input_manager(&display)
        .expect("text inputs");
    runtime.create_idle_notifier(&display).expect("idle");
    if let Some(by_visibility) = by_visibility {
        runtime.set_idle_inhibit_by_visibility(by_visibility);
    }
    runtime
        .create_idle_inhibit_manager(&display)
        .expect("inhibitors");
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
    };
    let thread = ClientThread::spawn(&path, move || {
        // Until the backend has started there is no output.
        stage.run(|_| ());
        body(&mut stage);
    });
    let mut app = App {
        runtime: runtime.clone(),
        commands: receiver,
        wake: woken,
        window: None,
        keyboards: Vec::new(),
        allowed: None,
        asked: Vec::new(),
        may_unlock: true,
        placed: Vec::new(),
        heard: Vec::new(),
        panel: None,
        panels: Vec::new(),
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

#[test]
fn a_program_types_nothing_at_the_lock_screen() {
    with_stage(|stage| {
        stage.run(App::plug_in);
        let mut typist = stage.connect("typist");
        // The seat's until the session is locked.
        let before = typist.keyboard();
        before.modifiers(1);
        typist.sync();
        let mut locker = stage.connect("lock");
        locker.listen();
        let _lock = locker.lock();
        assert_eq!(locker.log.keymap, Some("real"));
        assert_eq!(locker.told().last().expect("the focus"), "^0");
        assert_eq!(stage.run(|app| app.asked.len()), 1);
        let after = typist.keyboard();
        assert_eq!(stage.run(|app| app.asked.len()), 2);
        assert_eq!(stage.heard(), ["new", "locked", "new"]);

        let told = locker.log.told_modifiers;
        for keyboard in [&before, &after] {
            keyboard.tap(A);
            keyboard.modifiers(1);
            keyboard.keymap();
            keyboard.press(B);
            keyboard.0.modifiers(0, 0, 0, 1);
        }
        typist.sync();
        assert_eq!(locker.told(), [""; 0]);
        assert_eq!(stage.heard(), [""; 0]);

        assert_eq!(locker.log.told_modifiers, told);

        // The user does type.
        stage.run(|app| app.key(SHIFT, true));
        stage.tap(A);
        stage.run(|app| app.key(SHIFT, false));
        assert_eq!(locker.told(), ["+42", "^1", "+30", "-30", "-42", "^0"]);
        assert_eq!(locker.log.keymap, Some("real"));
        assert_eq!(stage.heard(), ["+42", "+30", "-30", "-42"]);

        // Nor does it change anything if they go.
        after.0.destroy();
        typist.connection.flush().expect("flush");
        typist.sync();
        stage.tap(C);
        assert_eq!(locker.told(), ["+46", "-46"]);
    });
}

#[test]
fn a_program_can_type_again_after_the_unlock() {
    with_stage(|stage| {
        stage.run(App::plug_in);
        let mut window = stage.window();
        let mut typist = stage.connect("typist");
        let keyboard = typist.keyboard();
        keyboard.press(A);
        keyboard.press(B);
        typist.sync();
        window.told();
        let mut locker = stage.connect("lock");
        locker.listen();
        stage.heard();
        let lock = locker.lock();
        // The handler does not wait for a release for ever.
        assert_eq!(stage.heard(), ["locked", "-30", "-48"]);
        assert_eq!(window.told(), ["leave", "real"]);
        assert!(locker.told().contains(&"lock []".into()));
        keyboard.release(B);
        keyboard.press(C);
        typist.sync();
        assert_eq!(stage.heard(), [""; 0]);

        lock.unlock_and_destroy();
        locker.sync();
        assert_eq!(stage.heard(), ["unlock?", "unlocked"]);
        let told = window.told();
        assert!(told.contains(&"window []".into()), "{told:?}");
        // The seat keeps the keyboard that it has, until another one is typed on.
        assert_eq!(window.log.keymap, Some("real"), "{told:?}");
        keyboard.release(A);
        keyboard.release(C);
        typist.sync();
        assert!(stage.heard().is_empty(), "nobody heard of the press");
        assert_eq!(window.told(), [""; 0]);
        keyboard.tap(A);
        keyboard.tap(B);
        keyboard.tap(C);
        typist.sync();
        let all = ["+30", "-30", "+48", "-48", "+46", "-46"];
        assert_eq!(stage.heard(), all);
        let told = window.told();
        assert_eq!(told[0], "theirs");
        assert_eq!(told[1..], all);
    });
}

#[test]
fn a_program_points_at_nothing_on_the_lock_screen() {
    with_stage(|stage| {
        let mut window = stage.window();
        let mut typist = stage.connect("typist");
        let before = typist.pointer();
        window.sync();
        before.to(1, 1);
        before.button(true);
        typist.sync();
        assert_eq!(window.told(), ["p window", "p+272"]);
        assert_eq!(stage.heard(), ["motion", "button+272"]);
        let mut locker = stage.connect("lock");
        locker.listen();
        let lock = locker.lock();
        assert_eq!(stage.heard(), ["locked", "button-272"]);
        locker.told();
        let after = typist.pointer();
        assert_eq!(stage.run(|app| app.asked.len()), 2);
        before.button(false);
        for pointer in [&before, &after] {
            pointer.everything();
        }
        after.button(true);
        typist.sync();
        assert_eq!(locker.told(), [""; 0]);
        assert_eq!(stage.heard(), [""; 0]);

        window.told();
        lock.unlock_and_destroy();
        locker.sync();
        window.told();
        stage.heard();
        after.button(false);
        typist.sync();
        assert_eq!(stage.heard(), [""; 0]);
        // Were a button down for the seat, the pointer would not leave.
        before.to(900, 900);
        before.to(1, 1);
        before.button(true);
        before.button(false);
        typist.sync();
        assert_eq!(window.told(), ["p leave", "p window", "p+272", "p-272"]);
        assert_eq!(
            stage.heard(),
            ["motion", "motion", "button+272", "button-272"]
        );
    });
}

#[test]
fn the_handler_lets_those_that_it_knows() {
    with_stage(|stage| {
        stage.run(|app| {
            app.plug_in();
            app.allowed = Some("osk");
        });
        let mut engine = stage.connect("engine");
        let (path, _open) = engine.sandbox("osk");
        let (other_path, _other_open) = engine.sandbox("other");
        let mut osk = Client::connect(&path, "osk");
        let mut other = Client::connect(&other_path, "other");
        let known = osk.keyboard();
        let pointer = osk.pointer();
        let unknown = other.keyboard();
        known.press(B);
        osk.sync();
        let mut locker = stage.connect("lock");
        locker.listen();
        let lock = locker.lock();
        assert_eq!(locker.log.keymap, Some("theirs"));
        assert!(!stage.heard().contains(&"-48".into()), "it is down still");
        locker.told();

        let late = osk.keyboard();
        locker.told();
        unknown.tap(A);
        other.sync();
        assert_eq!(locker.told(), [""; 0]);
        known.release(B);
        known.tap(A);
        late.tap(C);
        pointer.to(500, 500);
        pointer.button(true);
        pointer.button(false);
        osk.sync();
        assert_eq!(
            locker.told(),
            ["-48", "+30", "-30", "+46", "-46", "p+272", "p-272"]
        );

        stage.run(|app| {
            assert_eq!(app.asked.len(), 4);
            // SAFETY: these always succeed.
            let ids = unsafe { (getuid(), getgid()) };
            let of = |device: fn(&VirtualDevice) -> bool, app_id: &str| {
                let it = app.asked.iter().filter(|input| device(&input.device()));
                let app_of = |input: &&VirtualInput| {
                    assert_eq!(input.pid(), Some(std::process::id()));
                    assert_eq!((input.uid(), input.gid()), ids);
                    let context = input.security_context().expect("a context");
                    assert_eq!(context.sandbox_engine(), Some("org.wlr.test"));
                    context.app_id() == Some(app_id)
                };
                it.filter(app_of).count()
            };
            let keyboard = |device: &VirtualDevice| matches!(device, VirtualDevice::Keyboard(_));
            let pointer = |device: &VirtualDevice| matches!(device, VirtualDevice::Pointer(_));
            assert_eq!([of(keyboard, "osk"), of(pointer, "osk")], [2, 1]);
            assert_eq!([of(keyboard, "other"), of(pointer, "other")], [1, 0]);
        });

        // Not with the next locker, if the handler thinks otherwise by then.
        known.press(B);
        pointer.button(true);
        osk.sync();
        stage.run(|app| app.allowed = None);
        drop((lock, locker));
        std::thread::sleep(Duration::from_millis(50));
        stage.heard();
        known.press(C);
        osk.sync();
        assert_eq!(stage.heard(), ["+46"], "asked only by then");
        let mut second = stage.connect("lock");
        second.listen();
        let _lock = second.lock();
        let heard = stage.heard();
        assert_eq!(heard, ["locked", "-48", "-46", "button-272"]);
        second.told();
        known.release(B);
        known.tap(A);
        pointer.everything();
        osk.sync();
        assert_eq!(second.told(), [""; 0]);
        assert_eq!(stage.heard(), [""; 0]);
    });
}

unsafe extern "C" {
    fn getuid() -> u32;
    fn getgid() -> u32;
}

#[test]
fn a_lock_screen_without_a_real_keyboard_gets_the_next_one() {
    with_stage(|stage| {
        let mut typist = stage.connect("typist");
        let first = typist.keyboard();
        let mut locker = stage.connect("lock");
        let mut late = stage.connect("late");
        locker.listen();
        let lock = locker.lock();
        locker.told();
        first.tap(A);
        let second = typist.keyboard();
        second.tap(A);
        first.0.destroy();
        second.0.destroy();
        typist.sync();
        assert_eq!(locker.told(), [""; 0]);
        // Clients see none of it.
        locker.sync();
        late.sync();
        assert_eq!(late.log.capabilities.last(), locker.log.capabilities.last());
        assert_eq!(late.log.capabilities.len(), 1);

        stage.run(App::plug_in);
        stage.tap(A);
        let told = locker.told();
        assert_eq!(told[told.len() - 2..], ["+30", "-30"]);
        assert_eq!(locker.log.keymap, Some("real"));

        // After the unlock the seat is what there is.
        stage.run(App::unplug);
        lock.unlock_and_destroy();
        locker.sync();
        let keyboard = wl_seat::Capability::Keyboard.bits();
        let has = locker.log.capabilities.last().expect("told");
        assert_eq!(has & keyboard, 0);
    });
}

#[test]
fn a_program_does_not_give_a_locked_seat_a_keyboard() {
    with_stage(|stage| {
        let mut locker = stage.connect("lock");
        let mut typist = stage.connect("typist");
        let before = *locker.log.capabilities.last().expect("none");
        let lock = locker.lock();
        let _keyboard = typist.keyboard();
        let _pointer = typist.pointer();
        locker.sync();
        assert_eq!(locker.log.capabilities, [before]);
        lock.unlock_and_destroy();
        locker.sync();
        let keyboard = wl_seat::Capability::Keyboard.bits();
        let after = *locker.log.capabilities.last().expect("some");
        assert_eq!(after & keyboard, keyboard);
    });
}

#[test]
fn a_program_is_not_the_user_coming_back() {
    with_stage(|stage| {
        stage.run(App::plug_in);
        let mut typist = stage.connect("typist");
        let keyboard = typist.keyboard();
        let pointer = typist.pointer();
        let mut locker = stage.connect("lock");
        let _lock = locker.lock();
        locker.watch_idle();
        locker.until("idle");
        keyboard.tap(A);
        pointer.everything();
        typist.sync();
        assert_eq!(locker.told(), [""; 0]);
        stage.tap(A);
        assert_eq!(locker.told(), ["back"]);
    });
}

/// Or it would know how long the password is, and its rhythm.
#[test]
fn a_program_does_not_see_each_key_at_the_lock_screen() {
    with_stage(|stage| {
        stage.run(App::plug_in);
        let mut watcher = stage.connect("watcher");
        watcher.watch_idle_for(Duration::from_millis(50));
        watcher.until("idle");
        let mut locker = stage.connect("lock");
        let lock = locker.lock();
        watcher.told();
        let type_on = |stage: &mut Stage, watcher: &mut Client| {
            for _ in 0..8 {
                stage.tap(A);
                std::thread::sleep(Duration::from_millis(100));
            }
            let told = watcher.told();
            told.iter().filter(|line| *line == "back").count()
        };
        stage.heard();
        assert_eq!(type_on(stage, &mut watcher), 1);
        assert_eq!(stage.heard().len(), 16, "the handler hears of all");
        assert_eq!(type_on(stage, &mut watcher), 0);

        // The first one wakes a dark screen.
        stage.run(|app| {
            let output = app.runtime.rt_debug_known_outputs()[0];
            // SAFETY: the output is live, and the state is finished.
            unsafe {
                let mut state = std::mem::zeroed();
                sys::wlr_output_state_init(&raw mut state);
                sys::wlr_output_state_set_enabled(&raw mut state, false);
                assert!(sys::wlr_output_commit_state(output, &raw const state));
                sys::wlr_output_state_finish(&raw mut state);
            }
        });
        assert_eq!(type_on(stage, &mut watcher), 1);
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(type_on(stage, &mut watcher), 1, "it is told of some");

        lock.unlock_and_destroy();
        locker.sync();
        for _ in 0..3 {
            stage.tap(A);
            watcher.until("idle");
            stage.tap(A);
            assert_eq!(watcher.told().first().expect("told"), "back");
            watcher.until("idle");
        }
        // At another lock as well.
        let _lock = stage.connect("lock").lock();
        watcher.told();
        assert_eq!(type_on(stage, &mut watcher), 1);
    });
}

/// Its grab is of a keyboard, which can be another one by the unlock.
#[test]
fn an_input_method_has_the_keyboard_of_the_seat_after_the_unlock() {
    with_stage(|stage| {
        stage.run(App::plug_in);
        let mut typist = stage.connect("typist");
        let keyboard = typist.keyboard();
        let mut writer = stage.connect("writer");
        let qh = writer.queue.handle();
        let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 =
            writer.globals.bind(&qh, 1..=1, ()).expect("methods");
        let _grab = manager
            .get_input_method(&writer.seat, &qh, ())
            .grab_keyboard(&qh, ());
        assert_eq!(writer.told(), ["theirs"]);
        let mut locker = stage.connect("lock");
        let lock = locker.lock();
        keyboard.0.destroy();
        typist.sync();
        assert_eq!(writer.told(), [""; 0]);
        lock.unlock_and_destroy();
        locker.sync();
        assert_eq!(writer.told(), ["real"]);
    });
}

/// A lock screen with a text field is no different: what is typed there is between
/// it and the user.
#[test]
fn an_input_method_neither_writes_nor_reads_at_the_lock_screen() {
    with_stage(|stage| {
        stage.run(App::plug_in);
        let mut window = stage.window();
        let mut writer = stage.connect("writer");
        let method = writer.input_method();
        let field = window.field();
        assert_eq!(writer.told(), ["im on", "im around"]);
        method.write(&mut writer);
        assert!(window.told().ends_with(&["field written".into()]));

        let mut locker = stage.connect("lock");
        // One from before the focus, and one from after it.
        let early = locker.field();
        locker.listen();
        let lock = locker.lock();
        assert_eq!(writer.told(), ["im off"]);
        assert!(window.told().contains(&"field leave".into()));
        locker.write(&early);
        let late = locker.field();
        let is_active = |app: &mut App| app.runtime.input_method_active();
        assert!(!stage.run(is_active));
        assert_eq!(writer.told(), [""; 0]);
        method.write(&mut writer);
        // What the one that had the focus asks for does not count either.
        window.write(&field);
        method.write(&mut writer);
        assert_eq!(writer.told(), [""; 0]);
        assert_eq!(window.told(), [""; 0]);
        let told = locker.told();
        assert!(told.contains(&"lock []".into()), "{told:?}");
        let of_field = |line: &String| line.starts_with("field");
        assert!(!told.iter().any(of_field), "{told:?}");

        // Nor does one that is there only now, if the lock screen gets another
        // focus.
        method.0.destroy();
        writer.sync();
        let method = writer.input_method();
        locker.write(&late);
        method.write(&mut writer);
        assert_eq!(writer.told(), [""; 0]);
        assert_eq!(locker.told(), [""; 0]);

        lock.unlock_and_destroy();
        locker.sync();
        assert!(window.told().contains(&"field enter".into()));
        window.write(&field);
        assert_eq!(writer.told(), ["im on", "im around"]);
        method.write(&mut writer);
        assert_eq!(window.told(), ["field begun", "field written"]);
    });
}

#[test]
fn an_input_method_shows_nothing_on_the_lock_screen() {
    with_stage(|stage| {
        let mut writer = stage.connect("writer");
        let method = writer.input_method();
        let qh = writer.queue.handle();
        let surface = writer.surface();
        method.0.get_input_popup_surface(&surface, &qh, ());
        writer.sync();
        let mut locker = stage.connect("lock");
        let _lock = locker.lock();
        let surface = writer.surface();
        method.0.get_input_popup_surface(&surface, &qh, ());
        writer.sync();
        assert_eq!(stage.run(|app| app.placed.clone()), [[false, true]; 2]);
    });
}

#[test]
fn a_lock_screen_that_is_none_any_more_does_not_keep_the_screen_on() {
    with_stage(|stage| {
        stage.run(|app| app.may_unlock = false);
        let mut watcher = stage.connect("watcher");
        watcher.watch_idle();
        for has_surface in [true, false] {
            let mut locker = stage.connect("lock");
            locker.inhibits = true;
            let lock = locker.lock();
            watcher.told();
            std::thread::sleep(2 * IDLE);
            assert_eq!(watcher.told(), [""; 0]);
            let start = Instant::now();
            if has_surface {
                // It may not.
                lock.unlock_and_destroy();
            } else {
                // As it does when the output goes.
                locker.lock_surface.take().expect("one").destroy();
            }
            locker.sync();
            watcher.until("idle");
            assert!(start.elapsed() >= IDLE);
            assert!(stage.run(|app| app.runtime.is_session_locked()));
        }
    });
}

#[test]
fn only_the_lock_screen_keeps_a_locked_screen_on() {
    with_stage(|stage| {
        let mut film = stage.connect("film");
        let surface = film.open_window();
        let inhibitor = film.inhibit(&surface);
        film.sync();
        let mut watcher = stage.connect("watcher");
        watcher.watch_idle();
        std::thread::sleep(2 * IDLE);
        assert_eq!(watcher.told(), [""; 0]);

        // From the lock on, and not from when it was not counted.
        let mut locker = stage.connect("lock");
        locker.shows = false;
        let start = Instant::now();
        let lock = locker.lock();
        watcher.until("idle");
        assert!(start.elapsed() >= IDLE);
        // Nor does another one count.
        let second = film.inhibit(&surface);
        film.sync();
        std::thread::sleep(2 * IDLE);
        assert_eq!(watcher.told(), [""; 0]);

        lock.unlock_and_destroy();
        locker.sync();
        assert_eq!(watcher.told(), ["back"]);
        inhibitor.destroy();
        film.sync();
        std::thread::sleep(2 * IDLE);
        assert_eq!(watcher.told(), [""; 0], "there is the other");
        let start = Instant::now();
        second.destroy();
        film.sync();
        watcher.until("idle");
        assert!(start.elapsed() >= IDLE);

        // One that the surface had before it was the lock screen's.
        let mut second = stage.connect("lock");
        second.inhibits = true;
        let _lock = second.lock();
        assert_eq!(watcher.told(), ["back"]);
        std::thread::sleep(2 * IDLE);
        assert_eq!(watcher.told(), [""; 0]);
        // Nor does what is not mapped count there.
        let on_it = second.inhibiting.take().expect("one");
        on_it.attach(None, 0, 0);
        on_it.commit();
        let (_, width, height) = second.log.configured.expect("a size");
        let below = second.below.take().expect("one");
        second.paint(&below, width, height);
        watcher.until("idle");
    });
}

/// A client that is told when nobody is there.
struct Watcher {
    client: Client,
    is_idle: bool,
}

impl Watcher {
    fn new(stage: &Stage) -> Self {
        let mut client = stage.connect("watcher");
        client.watch_idle();
        let is_idle = false;
        Self { client, is_idle }
    }

    /// Whether something keeps the session from being idle from now on, and nothing
    /// changes that by itself.
    fn sees_inhibited(&mut self, inhibited: bool, when: &str) {
        match (self.is_idle, inhibited) {
            (true, true) => assert_eq!(self.client.told(), ["back"], "{when}"),
            (false, false) => self.client.until("idle"),
            _ => {}
        }
        self.is_idle = !inhibited;
        std::thread::sleep(2 * IDLE);
        assert_eq!(self.client.told(), [""; 0], "{when}");
    }
}

/// Also one that is made before the surface is a window, on the window itself or on
/// something in it.
// Mutation checks: count one that is not mapped; do not hear of the map, or of the
// unmap; let a surface on the window go by itself; count what is said not to; forget
// that when the window is unmapped.
#[test]
fn an_idle_inhibitor_counts_while_its_window_is_there_to_be_seen() {
    for within in [false, true] {
        with_stage(move |stage| {
            let mut watcher = Watcher::new(stage);
            let mut film = stage.connect("film");
            let window = film.surface();
            let surface = if within {
                film.on(&window)
            } else {
                window.clone()
            };
            let inhibitor = film.inhibit(&surface);
            film.sync();
            watcher.sees_inhibited(!within, "only a subsurface has a role by now");
            film.window_of(&window);
            film.sync();
            watcher.sees_inhibited(false, "not mapped yet");
            film.show(&window);
            watcher.sees_inhibited(true, "mapped");
            film.hide(&window);
            watcher.sees_inhibited(false, "unmapped");
            film.show(&window);
            watcher.sees_inhibited(true, "mapped again");

            let say = |stage: &mut Stage, counts| {
                let said = stage.run(move |app| {
                    let window = app.window.expect("a window");
                    app.runtime.set_toplevel_idle_inhibit(window, counts)
                });
                assert_eq!(said, Some(()));
            };
            say(stage, false);
            watcher.sees_inhibited(false, "minimized");
            say(stage, false);
            film.hide(&window);
            film.show(&window);
            watcher.sees_inhibited(false, "minimized still");
            // Another window is not concerned.
            let mut other = stage.connect("other");
            let others = other.open_window();
            let its = other.inhibit(&others);
            other.sync();
            watcher.sees_inhibited(true, "another one");
            its.destroy();
            other.sync();
            watcher.sees_inhibited(false, "the other one gone");
            stage.run(|app| app.window = None);
            film.hide(&window);
            film.show(&window);
            say(stage, true);
            watcher.sees_inhibited(true, "shown again");
            inhibitor.destroy();
            film.sync();
            watcher.sees_inhibited(false, "gone");
        });
    }
}

/// A compositor from before 0.20.44 that says nothing has what it had: each counts for
/// as long as it is there, and while the session is locked those of the lock screen.
// Mutation checks: go by visibility from the start; have what is said of a window hold
// all the same, or forget it; do not look again when it is turned on or off.
#[test]
fn an_idle_inhibitor_counts_seen_or_not_unless_the_compositor_says_otherwise() {
    for said in [None, Some(false)] {
        with_stage_as(said, |stage| {
            let mut watcher = Watcher::new(stage);
            let mut film = stage.connect("film");
            let window = film.surface();
            film.window_of(&window);
            film.inhibit(&window);
            film.sync();
            watcher.sees_inhibited(true, "not mapped yet");
            film.show(&window);
            stage.run(|app| {
                let window = app.window.expect("a window");
                let said = app.runtime.set_toplevel_idle_inhibit(window, false);
                assert_eq!(said, Some(()));
            });
            watcher.sees_inhibited(true, "minimized");
            film.hide(&window);
            watcher.sees_inhibited(true, "unmapped");
            film.show(&window);

            let mut locker = stage.connect("lock");
            let lock = locker.lock();
            watcher.sees_inhibited(false, "locked");
            lock.unlock_and_destroy();
            locker.sync();
            watcher.sees_inhibited(true, "unlocked");
            let mut second = stage.connect("lock");
            second.inhibits = true;
            let lock = second.lock();
            let on_it = second.inhibiting.take().expect("one");
            second.hide(&on_it);
            watcher.sees_inhibited(true, "of the lock screen");
            lock.unlock_and_destroy();
            second.sync();
            drop(second);

            for by_visibility in [true, false] {
                stage.run(move |app| {
                    let runtime = &app.runtime;
                    runtime.set_idle_inhibit_by_visibility(by_visibility);
                });
                watcher.sees_inhibited(!by_visibility, "of the minimized window");
            }
        });
    }
}

/// A program that has no window has its inhibitor on a surface that is nothing, and is
/// started to keep the screen on.
// Mutation checks: go by whether it is mapped; count it at the lock screen; do not look
// again when it commits.
#[test]
fn an_idle_inhibitor_of_no_window_counts_until_it_has_a_role() {
    with_stage(|stage| {
        let mut watcher = Watcher::new(stage);
        let mut helper = stage.connect("helper");
        let surface = helper.surface();
        let inhibitor = helper.inhibit(&surface);
        helper.sync();
        watcher.sees_inhibited(true, "made");
        surface.commit();
        helper.sync();
        watcher.sees_inhibited(true, "committed");

        let mut locker = stage.connect("lock");
        let lock = locker.lock();
        watcher.sees_inhibited(false, "locked");
        lock.unlock_and_destroy();
        locker.sync();
        watcher.sees_inhibited(true, "unlocked");
        inhibitor.destroy();
        helper.sync();
        watcher.sees_inhibited(false, "gone");

        helper.inhibit(&surface);
        helper.sync();
        watcher.sees_inhibited(true, "another one");
        // On one that is nothing itself, so it is never mapped.
        let nothing = helper.surface();
        helper.put_on(&surface, &nothing);
        helper.paint(&surface, 16, 16);
        watcher.sees_inhibited(false, "a subsurface");
    });
}

// Mutation check: go by the popup itself.
#[test]
fn an_idle_inhibitor_of_a_popup_goes_by_the_window() {
    with_stage(|stage| {
        let mut watcher = Watcher::new(stage);
        let mut film = stage.connect("film");
        let window = film.surface();
        let parent = film.window_of(&window);
        film.show(&window);
        let surface = film.surface();
        film.popup_of(&film.xdg(&surface), &parent);
        let on_it = film.on(&surface);
        film.show(&surface);
        film.inhibit(&on_it);
        film.sync();
        watcher.sees_inhibited(true, "open");
        for counts in [false, true] {
            stage.run(move |app| {
                let window = app.window.expect("a window");
                app.runtime.set_toplevel_idle_inhibit(window, counts);
            });
            watcher.sees_inhibited(counts, "by the window");
        }
        film.hide(&window);
        watcher.sees_inhibited(false, "closed with the window");
    });
}

/// Popups on one another, on a window that is there. wlroots closes them by a call to
/// itself for each, so there may not be any number.
#[derive(Clone, Copy, Debug)]
enum Chain {
    /// The one that is on the window first.
    FromTheWindow(usize),
    /// The one that is on the window last. Each surface was a popup before, or it could
    /// not be a parent.
    ToTheWindow(usize),
    /// One that is its own parent, which wlroots allows. It has no end.
    OnItself,
    /// On a surface that was a popup, whose own parent the next one was to be.
    Circle,
}

impl Chain {
    fn make(self, client: &Client, window: &xdg_surface::XdgSurface) {
        let used = || {
            let surface = client.xdg(&client.surface());
            client.popup_of(&surface, window).destroy();
            surface
        };
        match self {
            Chain::FromTheWindow(length) => {
                let mut last = window.clone();
                for _ in 0..length {
                    let next = client.xdg(&client.surface());
                    client.popup_of(&next, &last);
                    last = next;
                }
            }
            Chain::ToTheWindow(length) => {
                let all: Vec<_> = (0..length).map(|_| used()).collect();
                for pair in all.windows(2).rev() {
                    client.popup_of(&pair[1], &pair[0]);
                }
                client.popup_of(&all[0], window);
            }
            Chain::OnItself => {
                let surface = client.xdg(&client.surface());
                client.popup_of(&surface, &surface);
            }
            Chain::Circle => {
                let (first, second) = (used(), used());
                client.popup_of(&second, &first);
                client.popup_of(&first, &second);
            }
        }
    }
}

// Mutation checks: do not look at new popups; allow one level more, or one less; allow
// a parent that is no popup any more.
#[test]
fn a_client_with_popups_without_end_is_gone_and_nobody_else() {
    with_stage(|stage| {
        let mut watcher = Watcher::new(stage);
        let mut other = stage.connect("other");
        let others = other.open_window();
        for (chain, may) in [
            (Chain::FromTheWindow(60), true),
            (Chain::FromTheWindow(64), true),
            (Chain::FromTheWindow(65), false),
            (Chain::FromTheWindow(70), false),
            (Chain::ToTheWindow(2), false),
            (Chain::ToTheWindow(70), false),
            (Chain::OnItself, false),
            (Chain::Circle, false),
        ] {
            let mut client = stage.connect("rogue");
            let surface = client.surface();
            let window = client.window_of(&surface);
            client.show(&surface);
            chain.make(&client, &window);
            println!("{chain:?}");
            if may {
                // This closes them all.
                client.hide(&surface);
            } else {
                let code = xdg_wm_base::Error::InvalidPopupParent as u32;
                let shell = client.shell().clone();
                assert_eq!(client.error_for(&shell), code);
            }
        }
        other.inhibit(&others);
        other.sync();
        watcher.sees_inhibited(true, "the others go on");
        other.hide(&others);
        watcher.sees_inhibited(false, "and are heard");
    });
}

/// wlroots would abort, as it has to send a configure for it, which can't be before the
/// first commit. That is after a popup was made, and again after it was unmapped.
// Mutation checks: leave it to wlroots; forget the place, the token or the rules; do not
// hand the other requests on.
#[test]
fn a_popup_may_be_moved_before_it_has_a_place() {
    with_stage(|stage| {
        let mut client = stage.connect("menu");
        let surface = client.surface();
        let window = client.window_of(&surface);
        client.show(&surface);
        let on_it = client.surface();
        let popup = client.popup_of(&client.xdg(&on_it), &window);
        for token in [1, 3] {
            let place = client.place();
            place.set_size(32, 16);
            popup.reposition(&place, token);
            client.sync();
            assert_eq!(client.log.popup, [""; 0], "it has to commit first");
            // By which the compositor places it.
            let width = stage.run(|app| {
                let window = PopupParent::Toplevel(app.window.expect("a window"));
                let id = app.runtime.popups_of(window)[0];
                let popup = app.runtime.popup(id).expect("a popup");
                popup.positioner_rules().geometry().width
            });
            assert_eq!(width, 32);
            on_it.commit();
            client.sync();
            let at_first = [format!("by {token}"), "32x16".into()];
            assert_eq!(std::mem::take(&mut client.log.popup), at_first);

            client.paint(&on_it, 32, 16);
            popup.reposition(&client.place(), token + 1);
            client.sync();
            let later = [format!("by {}", token + 1), "64x64".into()];
            assert_eq!(std::mem::take(&mut client.log.popup), later);
            client.hide(&on_it);
        }
        // The compositor closed it, and then it is gone.
        client.show(&on_it);
        client.log.popup.clear();
        stage.run(|app| {
            let window = app.window.expect("a window");
            app.runtime.dismiss_popups_of(PopupParent::Toplevel(window));
        });
        popup.reposition(&client.place(), 5);
        client.sync();
        assert_eq!(client.log.popup, ["done"]);
        popup.destroy();
        client.sync();

        // A place that is none is an error, as at any time.
        let popup = client.popup_of(&client.xdg(&client.surface()), &window);
        let nowhere = client.shell().create_positioner(&client.queue.handle(), ());
        popup.reposition(&nowhere, 6);
        let code = xdg_wm_base::Error::InvalidPositioner as u32;
        let shell = client.shell().clone();
        assert_eq!(client.error_for(&shell), code);
    });
}

/// The client can't know yet that the menu, whose submenu it opens, was closed.
// Mutation check: go by whether the parent is still a popup alone.
#[test]
fn a_popup_may_be_on_one_that_was_just_closed() {
    with_stage(|stage| {
        let mut client = stage.connect("menu");
        let surface = client.surface();
        let window = client.window_of(&surface);
        client.show(&surface);
        let on_it = client.surface();
        let menu = client.xdg(&on_it);
        let popup = client.popup_of(&menu, &window);
        client.show(&on_it);
        let closed = stage.run(|app| {
            let window = app.window.expect("a window");
            app.runtime.dismiss_popups_of(PopupParent::Toplevel(window))
        });
        assert_eq!(closed, 1);
        let submenu = client.popup_of(&client.xdg(&client.surface()), &menu);
        client.sync();
        submenu.destroy();
        popup.destroy();
        // It can have another one after that.
        client.popup_of(&menu, &window);
        on_it.attach(None, 0, 0);
        client.show(&on_it);
    });
}

/// Each request of a panel is looked at before wlroots has it, and has to come there with
/// what the client gave.
// Mutation checks: give a request to another function, or one argument for another; do
// nothing for one.
#[test]
fn a_panel_gets_all_that_its_client_asks_for() {
    use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity as Keyboard};
    with_stage(|stage| {
        let mut client = stage.connect("panel");
        let surface = client.surface();
        let panel = client.panel_of(&surface, 5);
        // It would be an error to paint one that did not `ack_configure`.
        client.show(&surface);
        let mut says = |ask: &dyn Fn()| {
            stage.run(|app| app.panels.clear());
            ask();
            surface.commit();
            client.sync();
            stage.run(|app| app.panels.join(", "))
        };
        let at_first = "64x64 at  zone 0 margin 0 0 0 0 keyboard false Top edge None";
        assert_eq!(says(&|| ()), at_first);
        assert_eq!(
            says(&|| panel.set_size(48, 32)),
            "48x32 at  zone 0 margin 0 0 0 0 keyboard false Top edge None"
        );
        assert_eq!(
            says(&|| panel.set_anchor(Anchor::Bottom | Anchor::Left)),
            "48x32 at bl zone 0 margin 0 0 0 0 keyboard false Top edge None"
        );
        assert_eq!(
            says(&|| panel.set_margin(1, -2, 3, -4)),
            "48x32 at bl zone 0 margin 1 -2 3 -4 keyboard false Top edge None"
        );
        assert_eq!(
            says(&|| panel.set_exclusive_zone(-1)),
            "48x32 at bl zone -1 margin 1 -2 3 -4 keyboard false Top edge None"
        );
        assert_eq!(
            says(&|| panel.set_exclusive_zone(7)),
            "48x32 at bl zone 7 margin 1 -2 3 -4 keyboard false Top edge None"
        );
        assert_eq!(
            says(&|| panel.set_exclusive_edge(Anchor::Left)),
            "48x32 at bl zone 7 margin 1 -2 3 -4 keyboard false Top \
             edge Some((false, false, true, false))"
        );
        assert_eq!(
            says(&|| panel.set_layer(zwlr_layer_shell_v1::Layer::Bottom)),
            "48x32 at bl zone 7 margin 1 -2 3 -4 keyboard false Bottom \
             edge Some((false, false, true, false))"
        );
        assert_eq!(
            says(&|| panel.set_keyboard_interactivity(Keyboard::OnDemand)),
            "48x32 at bl zone 7 margin 1 -2 3 -4 keyboard true Bottom \
             edge Some((false, false, true, false))"
        );

        let menu = client.surface();
        let popup = client.xdg(&menu);
        let popup = popup.get_popup(None, &client.place(), &client.queue.handle(), ());
        panel.get_popup(&popup);
        client.show(&menu);
        assert_eq!(client.log.popup, ["64x64"]);
        let on_it = |app: &mut App| {
            let panel = app.panel.expect("a panel");
            app.runtime.popups_of(PopupParent::Layer(panel)).len()
        };
        assert_eq!(stage.run(on_it), 1);

        popup.destroy();
        stage.run(|app| app.panels.clear());
        panel.destroy();
        client.sync();
        assert_eq!(stage.run(|app| app.panels.join(", ")), "gone");
        // It is another one now, by a new object.
        surface.attach(None, 0, 0);
        client.panel_of(&surface, 5);
        client.show(&surface);

        // One that was never sent.
        let mut client = stage.connect("another panel");
        let panel = client.panel_of(&client.surface(), 5);
        panel.ack_configure(12345);
        let code = zwlr_layer_surface_v1::Error::InvalidSurfaceState as u32;
        assert_eq!(client.error_for(&panel), code);
    });
}

/// wlroots 0.20.3 reads the popup, and that is null then. The client can't know yet
/// that it was closed, but can see to it as well.
// Mutation checks: hand the `get_popup` on as it is; look at another object.
#[test]
fn a_popup_that_was_closed_may_be_given_to_a_panel() {
    with_stage(|stage| {
        let mut client = stage.connect("panel");
        let below = client.surface();
        let panel = client.panel_of(&below, 5);
        client.show(&below);
        let surface = client.surface();
        let window = client.window_of(&surface);
        client.show(&surface);
        let menu = client.surface();
        let popup = client.popup_of(&client.xdg(&menu), &window);
        client.show(&menu);
        client.hide(&surface);
        assert_eq!(client.log.popup, ["64x64", "done"]);
        panel.get_popup(&popup);
        client.sync();

        // As when the compositor closes one of the panel's own.
        let menu = client.surface();
        let own = client.xdg(&menu);
        let own = own.get_popup(None, &client.place(), &client.queue.handle(), ());
        panel.get_popup(&own);
        client.show(&menu);
        client.hide(&below);
        panel.get_popup(&own);
        client.sync();
        // And for a panel that is closed itself.
        stage.run(|app| {
            let panel = app.panel.expect("a panel");
            app.runtime.destroy_layer_surface(panel).expect("live");
        });
        client.sync();
        stage.run(|app| assert_eq!(app.panels.last().expect("one"), "gone"));
        panel.get_popup(&own);
        client.sync();
        own.destroy();
        popup.destroy();
        client.sync();

        // A popup that is there but has a parent is an error, as before.
        let panel = client.panel_of(&client.surface(), 5);
        client.show(&surface);
        let popup = client.popup_of(&client.xdg(&client.surface()), &window);
        panel.get_popup(&popup);
        assert_eq!(client.error_for(&panel), u32::MAX);
    });
}

/// libwayland refuses them before anybody is asked, whoever sees to the requests.
#[test]
fn a_panel_has_no_requests_of_a_later_version() {
    with_stage(|stage| {
        // `set_layer` came with 2, `set_exclusive_edge` with 5.
        for (version, opcode, known) in [(1, 8, false), (2, 8, true), (4, 9, false), (5, 9, true)] {
            let mut client = stage.connect("panel");
            let surface = client.surface();
            let panel = client.panel_of(&surface, version);
            client.show(&surface);
            // The library sends none that it knows to be refused.
            let words = [panel.id().protocol_id(), 12 << 16 | opcode, 1];
            let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
            client.socket.write_all(&bytes).expect("a request");
            if known {
                client.sync();
            } else {
                // `wl_display.error.invalid_method`.
                let display = client.connection.display();
                assert_eq!(client.error_for(&display), 1, "{version}");
            }
        }
    });
}

#[test]
fn an_idle_inhibitor_of_a_panel_counts_while_that_is_mapped() {
    with_stage(|stage| {
        let mut watcher = Watcher::new(stage);
        let mut panel = stage.connect("panel");
        let surface = panel.surface();
        panel.inhibit(&surface);
        panel.sync();
        watcher.sees_inhibited(true, "it has no role yet");
        panel.panel_of(&surface, 5);
        panel.sync();
        watcher.sees_inhibited(false, "not mapped yet");
        panel.show(&surface);
        watcher.sees_inhibited(true, "mapped");
        panel.hide(&surface);
        watcher.sees_inhibited(false, "unmapped");
        panel.show(&surface);
        watcher.sees_inhibited(true, "mapped again");
    });
}

#[test]
fn the_seat_goes_back_to_another_keyboard_when_one_goes() {
    with_stage(|stage| {
        stage.run(App::plug_in);
        let mut window = stage.window();
        let mut typist = stage.connect("typist");
        let keyboard = typist.keyboard();
        keyboard.tap(A);
        typist.sync();
        assert!(window.told().ends_with(&["+30".into(), "-30".into()]));
        assert_eq!(window.log.keymap, Some("theirs"));
        keyboard.0.destroy();
        typist.sync();
        stage.tap(B);
        let told = window.told();
        assert_eq!(told[told.len() - 2..], ["+48", "-48"]);
        assert_eq!(window.log.keymap, Some("real"));

        // The one that was there first is not the seat's.
        stage.run(App::plug_in);
        stage.run(App::unplug);
        stage.tap(B);
        let told = window.told();
        assert_eq!(told[told.len() - 2..], ["+48", "-48"]);
    });
}

#[test]
fn a_locker_that_may_not_unlock_leaves_it_locked() {
    with_stage(|stage| {
        stage.run(|app| {
            app.plug_in();
            app.may_unlock = false;
            app.allowed = Some("mouse");
        });
        let mut window = stage.window();
        let mut engine = stage.connect("engine");
        let (path, _open) = engine.sandbox("mouse");
        let mut mouse = Client::connect(&path, "mouse");
        let pointer = mouse.pointer();
        window.sync();
        pointer.to(1, 1);
        mouse.sync();
        let mut locker = stage.connect("lock");
        locker.listen();
        let lock = locker.lock();
        let told = window.told();
        assert!(told.contains(&"p leave".into()), "{told:?}");
        stage.heard();
        lock.unlock_and_destroy();
        // No error, and no word.
        locker.sync();
        assert_eq!(stage.heard(), ["unlock?"]);
        let is_locked = |app: &mut App| {
            app.focus_window();
            app.runtime.is_session_locked()
        };
        assert!(stage.run(is_locked));
        pointer.to(2, 2);
        pointer.button(true);
        pointer.button(false);
        mouse.sync();
        stage.tap(A);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(window.told(), [""; 0]);

        // Not even its own process has to be there.
        let mut second = stage.connect("lock");
        second.listen();
        stage.heard();
        let lock = second.lock();
        assert_eq!(stage.heard(), ["locked"]);
        stage.tap(A);
        let told = second.told();
        assert_eq!(told[told.len() - 2..], ["+30", "-30"]);
        assert_eq!(window.told(), [""; 0]);
        stage.run(|app| app.may_unlock = true);
        stage.heard();
        lock.unlock_and_destroy();
        second.sync();
        assert_eq!(stage.heard(), ["unlock?", "unlocked"]);
        let told = window.told();
        assert!(told.contains(&"window []".into()), "{told:?}");
        assert!(told.contains(&"p window".into()), "{told:?}");
        stage.tap(A);
        assert_eq!(window.told(), ["+30", "-30"]);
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
            log.capabilities.push(capabilities.into());
            log.take_devices(seat, qh);
        }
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
            wl_keyboard::Event::Keymap { fd, size, .. } => log.keymap(fd, size),
            wl_keyboard::Event::Enter { keys, .. } => {
                let keys: Vec<u32> = keys
                    .as_chunks()
                    .0
                    .iter()
                    .map(|key| u32::from_ne_bytes(*key))
                    .collect();
                log.lines.push(format!("{} {keys:?}", log.name));
            }
            wl_keyboard::Event::Leave { .. } => log.lines.push("leave".into()),
            wl_keyboard::Event::Key { key, state, .. } => {
                let pressed = state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                let sign = if pressed { '+' } else { '-' };
                log.lines.push(format!("{sign}{key}"));
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                log.told_modifiers += 1;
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
        if let zwp_input_method_keyboard_grab_v2::Event::Keymap { fd, size, .. } = event {
            log.keymap(fd, size);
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
        match event {
            zwp_input_method_v2::Event::Activate => log.lines.push("im on".into()),
            zwp_input_method_v2::Event::Deactivate => log.lines.push("im off".into()),
            zwp_input_method_v2::Event::SurroundingText { text, .. } => {
                log.lines.push(format!("im {text}"));
            }
            zwp_input_method_v2::Event::Done => log.done += 1,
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
        match event {
            zwp_text_input_v3::Event::Enter { .. } => log.lines.push("field enter".into()),
            zwp_text_input_v3::Event::Leave { .. } => log.lines.push("field leave".into()),
            zwp_text_input_v3::Event::PreeditString { text, .. }
            | zwp_text_input_v3::Event::CommitString { text } => {
                log.lines
                    .push(format!("field {}", text.unwrap_or_default()));
            }
            _ => {}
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
            wl_pointer::Event::Enter { .. } => log.lines.push(format!("p {}", log.name)),
            wl_pointer::Event::Leave { .. } => log.lines.push("p leave".into()),
            wl_pointer::Event::Button { button, state, .. } => {
                let pressed = state == WEnum::Value(wl_pointer::ButtonState::Pressed);
                let sign = if pressed { '+' } else { '-' };
                log.lines.push(format!("p{sign}{button}"));
            }
            wl_pointer::Event::Axis { .. } => log.lines.push("p axis".into()),
            _ => {}
        }
    }
}

impl Dispatch<ext_idle_notification_v1::ExtIdleNotificationV1, ()> for Log {
    fn event(
        log: &mut Self,
        _: &ext_idle_notification_v1::ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => log.lines.push("idle".into()),
            ext_idle_notification_v1::Event::Resumed => log.lines.push("back".into()),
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

impl Dispatch<xdg_popup::XdgPopup, ()> for Log {
    fn event(
        log: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_popup::Event::Configure { width, height, .. } => {
                log.popup.push(format!("{width}x{height}"));
            }
            xdg_popup::Event::Repositioned { token } => log.popup.push(format!("by {token}")),
            _ => log.popup.push("done".into()),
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
            log.configured = Some((serial, width as i32, height as i32));
        }
    }
}

delegate_noop!(Log: wl_compositor::WlCompositor);
delegate_noop!(Log: wl_shm_pool::WlShmPool);
delegate_noop!(Log: wl_subcompositor::WlSubcompositor);
delegate_noop!(Log: wl_subsurface::WlSubsurface);
delegate_noop!(Log: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Log: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
delegate_noop!(Log: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(Log: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(Log: wp_security_context_manager_v1::WpSecurityContextManagerV1);
delegate_noop!(Log: wp_security_context_v1::WpSecurityContextV1);
delegate_noop!(Log: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(Log: zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1);
delegate_noop!(Log: zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1);
delegate_noop!(Log: zwp_input_method_manager_v2::ZwpInputMethodManagerV2);
delegate_noop!(Log: ignore zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2);
delegate_noop!(Log: zwp_text_input_manager_v3::ZwpTextInputManagerV3);
delegate_noop!(Log: ext_idle_notifier_v1::ExtIdleNotifierV1);
delegate_noop!(Log: ignore wl_output::WlOutput);
delegate_noop!(Log: ignore wl_shm::WlShm);
delegate_noop!(Log: ignore wl_buffer::WlBuffer);
delegate_noop!(Log: ignore wl_surface::WlSurface);
delegate_noop!(Log: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Log: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Log: xdg_positioner::XdgPositioner);
delegate_noop!(Log: zwlr_layer_shell_v1::ZwlrLayerShellV1);
