//! Replacing the renderer of a running compositor: what is on the screen before
//! and after, pixel by pixel, for clients that draw once and then say nothing.
//!
//! One headless compositor with two outputs, driven by a script: draw, change
//! something, draw again. Every shot is what an output is about to show, read
//! back from the frame that the scene asked for by itself. Nothing here asks for
//! a frame after a switch, so a shot also says that the switch did.
//!
//! The pixman renderer never loses a GPU, so the tests of a loss emit wlroots'
//! signal themselves. The tests at the end need a render node, on which OpenGL
//! may well be a software one.

mod common;

use std::collections::VecDeque;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use common::client::ClientThread;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1;
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use wlr::{
    Backend, CursorShape, Display, Error, LayerSurface, LayerSurfaceId, Output, OutputId,
    RendererChoice, RendererKind, Runtime, Surface, ToplevelId, Until,
};
use wlr_sys as sys;

/// Bytes R, G, B, A.
type Color = [u8; 4];

const BLACK: Color = [0, 0, 0, 255];
const GREEN: Color = [0, 200, 0, 255];
const BLUE: Color = [0, 0, 200, 255];
const RED: Color = [200, 0, 0, 255];
const YELLOW: Color = [200, 200, 0, 255];
const PINK: Color = [200, 0, 200, 255];
const GREY: Color = [90, 90, 90, 255];
const WHITE: Color = [255; 4];

/// What an output shows.
struct Shot {
    width: u32,
    pixels: Vec<u8>,
}

impl Shot {
    fn at(&self, x: u32, y: u32) -> Color {
        let at = (y * self.width + x) as usize * 4;
        // The fourth byte means nothing on an output.
        [
            self.pixels[at],
            self.pixels[at + 1],
            self.pixels[at + 2],
            255,
        ]
    }

    /// The pixels of a rectangle, to compare what has no single colour.
    fn part(&self, x: u32, y: u32, width: u32, height: u32) -> Vec<Color> {
        (y..y + height)
            .flat_map(|y| (x..x + width).map(move |x| self.at(x, y)))
            .collect()
    }
}

fn scene_output(runtime: &Runtime, output: OutputId) -> *mut sys::wlr_scene_output {
    let id = runtime.scene_output(output).expect("in the scene");
    runtime
        .with_scene_output(id, |output| output.as_ptr())
        .expect("a live scene output")
}

fn renderer_of(runtime: &Runtime, output: OutputId) -> *mut sys::wlr_renderer {
    // SAFETY: a live scene output's output is live.
    unsafe { (*(*scene_output(runtime, output)).output).renderer }
}

/// Draw `output` as `wlr_scene_output_commit` does, and keep a copy. `None` if
/// there is nothing new to show, or nothing to show it with.
fn draw(runtime: &Runtime, output: OutputId) -> Option<Shot> {
    let raw = scene_output(runtime, output);
    // SAFETY: the scene output is live and has a renderer and a mode. The state
    // is initialised before it is used and finished once. The texture is read and
    // freed before anything else happens.
    unsafe {
        if !sys::wlr_scene_output_needs_frame(raw) {
            return None;
        }
        let output = (*raw).output;
        let mut state = std::mem::zeroed::<sys::wlr_output_state>();
        sys::wlr_output_state_init(&raw mut state);
        let mut shot = None;
        if sys::wlr_scene_output_build_state(raw, &raw mut state, std::ptr::null()) {
            let texture = sys::wlr_texture_from_buffer((*output).renderer, state.buffer);
            assert!(!texture.is_null(), "a frame can be read");
            let (width, height) = ((*texture).width, (*texture).height);
            let mut pixels = vec![0; (width * height * 4) as usize];
            let mut options = std::mem::zeroed::<sys::wlr_texture_read_pixels_options>();
            options.data = pixels.as_mut_ptr().cast();
            options.format = u32::from_le_bytes(*b"AB24");
            options.stride = width * 4;
            assert!(sys::wlr_texture_read_pixels(texture, &raw const options));
            sys::wlr_texture_destroy(texture);
            assert!(sys::wlr_output_commit_state(output, &raw const state));
            shot = Some(Shot { width, pixels });
        }
        sys::wlr_output_state_finish(&raw mut state);
        let mut now = std::mem::zeroed();
        sys::wlr_scene_output_send_frame_done(raw, &raw mut now);
        shot
    }
}

/// Have the renderer say that its GPU is gone.
fn lose(runtime: &Runtime, output: OutputId) {
    let renderer = renderer_of(runtime, output);
    // SAFETY: live, and so is its signal. The data is what wlroots passes.
    unsafe {
        sys::wl_signal_emit_mutable(&raw mut (*renderer).events.lost, renderer.cast());
    }
}

/// Counts the renderer among [`DESTROYED`] when it is destroyed.
fn watch_destruction(renderer: *mut sys::wlr_renderer) {
    unsafe extern "C" fn destroyed(listener: *mut sys::wl_listener, _: *mut std::ffi::c_void) {
        DESTROYED.set(DESTROYED.get() + 1);
        // SAFETY: the box below, linked once. wlroots wants the list empty.
        unsafe {
            let link = &raw const (*listener).link;
            let (prev, next) = ((*link).prev, (*link).next);
            (*prev).next = next;
            (*next).prev = prev;
            drop(Box::from_raw(listener));
        }
    }
    // SAFETY: the renderer is live, and the listener until it is called.
    unsafe {
        let listener = Box::new(sys::wl_listener {
            link: std::mem::zeroed(),
            notify: destroyed,
        });
        sys::wl_signal_add(&raw mut (*renderer).events.destroy, Box::into_raw(listener));
    }
}

thread_local! {
    static DESTROYED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

type Step = Box<dyn FnOnce(&mut App)>;

struct App {
    runtime: Runtime,
    outputs: Vec<OutputId>,
    /// How many windows have to be up before the script starts.
    windows_wanted: usize,
    toplevels: Vec<ToplevelId>,
    layers: Vec<LayerSurfaceId>,
    unmapped: usize,
    /// What to do between two shots of the first output.
    script: VecDeque<Step>,
    /// Those shots, and the last of every other output by then.
    shots: Vec<Vec<Shot>>,
    latest: Vec<Option<Shot>>,
    /// Shots taken since the last step.
    fresh: bool,
    /// The step may go on only after this many switches.
    replacements_wanted: usize,
    replaced: Vec<RendererKind>,
    lost: usize,
    /// What `renderer_lost` asks for.
    on_lost: Option<RendererChoice>,
    commits: usize,
    commits_wanted: usize,
    /// Leave the outputs alone. See `Foreign`.
    paused: bool,
    opengl: Option<Foreign>,
    /// How many frames had something new to show.
    frames: usize,
    /// The first damage from now on destroys the scene output of this one.
    destroys: Option<OutputId>,
    destroyed: Option<OutputId>,
    /// How many of the renderers to come are lost as soon as they are in use.
    losses_to_come: usize,
    /// How often `should_stop` was asked, now and at each switch.
    turns: usize,
    replaced_at: Vec<usize>,
    deadline: Instant,
    done: bool,
}

impl App {
    fn new(runtime: &Runtime) -> App {
        App {
            runtime: runtime.clone(),
            outputs: Vec::new(),
            windows_wanted: 0,
            toplevels: Vec::new(),
            layers: Vec::new(),
            unmapped: 0,
            script: VecDeque::new(),
            shots: Vec::new(),
            latest: Vec::new(),
            fresh: false,
            replacements_wanted: 0,
            replaced: Vec::new(),
            lost: 0,
            on_lost: None,
            commits: 0,
            commits_wanted: 0,
            paused: false,
            opengl: None,
            frames: 0,
            destroys: None,
            destroyed: None,
            losses_to_come: 0,
            turns: 0,
            replaced_at: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(20),
            done: false,
        }
    }

    fn step(&mut self, step: impl FnOnce(&mut App) + 'static) {
        self.script.push_back(Box::new(step));
    }

    fn replace(&mut self, choice: RendererChoice) -> RendererKind {
        let kind = self.runtime.replace_renderer(choice).expect("a renderer");
        self.replacements_wanted += 1;
        kind
    }

    fn ready(&self) -> bool {
        (self.fresh || self.paused)
            && self.outputs.len() >= 2
            && std::iter::zip(&self.outputs, &self.latest)
                .all(|(id, shot)| shot.is_some() || self.destroyed == Some(*id))
            && self.toplevels.len() + self.layers.len() >= self.windows_wanted
            && self.replaced.len() >= self.replacements_wanted
            && self.commits >= self.commits_wanted
    }

    /// The colour of the first output in shot `shot` at a point.
    fn color(&self, shot: usize, x: u32, y: u32) -> Color {
        self.shots[shot][0].at(x, y)
    }
}

impl wlr::OutputHandler for App {
    fn new_output(&mut self, output: &Output<'_>) {
        output.enable_with_preferred_mode().expect("a mode");
        self.runtime.init_output(output).expect("init_output");
        self.outputs.push(output.id());
        self.latest.push(None);
        output.schedule_frame();
    }

    fn frame(&mut self, output: &Output<'_>) {
        let id = output.id();
        if self.paused || self.destroyed == Some(id) {
            return;
        }
        let which = self.outputs.iter().position(|known| *known == id);
        let shot = draw(&self.runtime, id);
        self.frames += usize::from(shot.is_some());
        if let (Some(which), Some(shot)) = (which, shot) {
            self.latest[which] = Some(shot);
            self.fresh |= which == 0;
        }
    }

    fn output_damaged(&mut self, _output: &Output<'_>, _damage: wlr::Region) {
        let Some(other) = self.destroys.take() else {
            return;
        };
        assert!(
            self.replaced.len() >= self.replacements_wanted,
            "no handler runs in the middle of a switch"
        );
        let id = self.runtime.scene_output(other).expect("in the scene");
        let destroyed = self.runtime.destroy_scene_output(id);
        destroyed.expect("nobody borrows it");
        self.destroyed = Some(other);
    }

    fn renderer_lost(&mut self, rt: &Runtime) {
        self.lost += 1;
        if let Some(choice) = self.on_lost {
            rt.replace_renderer(choice).expect("a renderer");
        }
    }

    fn renderer_replaced(&mut self, rt: &Runtime, kind: RendererKind) {
        assert_eq!(rt.renderer_kind(), Some(kind), "it is in use by now");
        self.replaced.push(kind);
        self.replaced_at.push(self.turns);
        if self.losses_to_come > 0 {
            self.losses_to_come -= 1;
            lose(rt, self.outputs[0]);
        }
        self.paused = false;
        if let Some(opengl) = self.opengl.take() {
            assert!(!opengl.holds_the_window());
            // Destroyed here, as the renderer that was replaced has been by now.
        }
        // Only what is drawn from here on counts.
        self.latest.iter_mut().for_each(|shot| *shot = None);
        self.fresh = false;
    }
}

impl wlr::ToplevelHandler for App {
    fn mapped(&mut self, toplevel: &wlr::Toplevel<'_>) {
        self.runtime.set_toplevel_position(toplevel.id(), 100, 100);
        self.toplevels.push(toplevel.id());
        // The last frame is of before.
        self.fresh = false;
    }

    fn unmapped(&mut self, _id: ToplevelId) {
        self.unmapped += 1;
    }

    fn layer_surface_commit(&mut self, surface: &LayerSurface<'_>) {
        if !self.layers.contains(&surface.id()) {
            self.runtime.configure_layer_surface(surface.id(), W, H);
        }
    }

    fn layer_surface_mapped(&mut self, id: LayerSurfaceId) {
        self.layers.push(id);
        self.fresh = false;
    }

    fn surface_committed(&mut self, _surface: &Surface<'_>) {
        self.commits += 1;
        self.fresh = false;
    }
}

impl wlr::SeatHandler for App {}
impl wlr::FdHandler for App {}

impl wlr::LoopHandler for App {
    fn should_stop(&mut self) -> bool {
        self.turns += 1;
        if self.ready() {
            // Taken here, where nothing is being drawn, and every client that is
            // waited for has been heard.
            let shots = self.latest.iter().flatten();
            self.shots.push(
                shots
                    .map(|shot| Shot {
                        width: shot.width,
                        pixels: shot.pixels.clone(),
                    })
                    .collect(),
            );
            self.fresh = false;
            match self.script.pop_front() {
                Some(step) => step(self),
                None => self.done = true,
            }
        }
        self.done || Instant::now() > self.deadline
    }
}

// --- the client ------------------------------------------------------------

const W: u32 = 64;
const H: u32 = 48;

enum Ask {
    /// Overwrite the pixels of every window without telling the server, but for
    /// those of `CommitOther`.
    Scribble(Color),
    /// Name the globals that a client connecting now would find.
    Globals,
    /// Give the toplevel a new shm buffer of this colour.
    Commit(Color),
    /// The same with another buffer, as a client that has two of them.
    CommitOther(Color),
    /// Give the toplevel a buffer of a single pixel, stretched, and destroy that.
    CommitPixel(Color),
    /// Destroy the buffer of `Commit`, and commit without one.
    Forget,
    /// Give the toplevel a dmabuf, or what passes for one.
    CommitDmabuf,
    /// Say something and wait for the answer.
    Ping,
}

#[derive(Default)]
struct Client;

/// A client with a toplevel and a layer surface that draws them once and then
/// does only what it is asked, one answer per question.
struct Idle {
    asks: Sender<Ask>,
    answers: Receiver<Vec<String>>,
    thread: ClientThread<()>,
}

impl Idle {
    fn spawn(socket: &str, toplevel: Color, layer: Color) -> Idle {
        let path = common::isolated_runtime_dir().join(socket);
        let shm_path = common::shm_path_for(&format!("{socket}-idle"));
        let stream = common::connect_socket(&path);
        let (asks, asked) = channel();
        let (answer, answers) = channel();
        let reconnect = path.clone();
        let thread = ClientThread::spawn(&path, move || {
            idle_client(
                stream, &reconnect, &shm_path, toplevel, layer, &asked, &answer,
            );
        });
        Idle {
            asks,
            answers,
            thread,
        }
    }

    /// Ask without waiting: the answer may need the server's next turn.
    fn send(&self, ask: Ask) {
        self.asks.send(ask).expect("the client lives");
    }

    fn answer(&self) -> Vec<String> {
        let answer = self.answers.recv_timeout(common::IO_TIMEOUT);
        answer.expect("the client answers")
    }

    fn end(self) {
        drop(self.asks);
        self.thread.join().expect("the client was never cut off");
    }
}

/// `color` as a wl_shm pixel of B, G, R and `fourth`.
fn shm_pixel(color: Color, fourth: u8) -> [u8; 4] {
    [color[2], color[1], color[0], fourth]
}

fn idle_client(
    stream: std::os::unix::net::UnixStream,
    server: &std::path::Path,
    shm_path: &std::path::Path,
    toplevel_color: Color,
    layer_color: Color,
    asked: &Receiver<Ask>,
    answer: &Sender<Vec<String>>,
) {
    let conn = Connection::from_socket(stream).expect("wrap the socket");
    let (globals, mut queue) = registry_queue_init::<Client>(&conn).expect("registry");
    let qh = queue.handle();
    let mut state = Client;
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=6, ()).expect("compositor");
    let wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=6, ()).expect("xdg_wm_base");
    let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
        globals.bind(&qh, 1..=4, ()).expect("layer shell");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1> = globals.bind(&qh, 3..=3, ()).ok();

    let viewporter: wp_viewporter::WpViewporter = globals.bind(&qh, 1..=1, ()).expect("viewporter");
    let pixels: wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1 =
        globals.bind(&qh, 1..=1, ()).expect("single pixels");

    let window = compositor.create_surface(&qh, ());
    let viewport = viewporter.get_viewport(&window, &qh, ());
    let xdg = wm_base.get_xdg_surface(&window, &qh, ());
    let _toplevel = xdg.get_toplevel(&qh, ());
    window.commit();
    let panel = compositor.create_surface(&qh, ());
    let layer = shell.get_layer_surface(
        &panel,
        None,
        zwlr_layer_shell_v1::Layer::Top,
        "idle".to_owned(),
        &qh,
        (),
    );
    layer.set_size(W, H);
    layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
    panel.commit();
    queue.roundtrip(&mut state).expect("configured");
    queue.roundtrip(&mut state).expect("acknowledged");

    let frame = (W * H * 4) as usize;
    let file = common::create_shm_backing(shm_path, frame as u64 * 4);
    let fill = |index: usize, color: Color, fourth: u8| {
        let pixels = shm_pixel(color, fourth).repeat((W * H) as usize);
        file.write_all_at(&pixels, (index * frame) as u64)
            .expect("draw");
    };
    let pool = shm.create_pool(file.as_fd(), frame as i32 * 4, &qh, ());
    let buffer = |index: usize, format| {
        let (width, height) = (W as i32, H as i32);
        let offset = (index * frame) as i32;
        pool.create_buffer(offset, width, height, width * 4, format, &qh, ())
    };
    let show = |surface: &wl_surface::WlSurface, buffer: &wl_buffer::WlBuffer| {
        surface.attach(Some(buffer), 0, 0);
        surface.damage(0, 0, W as i32, H as i32);
        surface.commit();
    };
    // The toplevel has no alpha, and says nothing with those bytes.
    fill(0, toplevel_color, 0);
    fill(1, layer_color, 255);
    let first = buffer(0, wl_shm::Format::Xrgb8888);
    let second = buffer(1, wl_shm::Format::Argb8888);
    let mut third = buffer(2, wl_shm::Format::Xrgb8888);
    let fourth = buffer(3, wl_shm::Format::Xrgb8888);
    show(&window, &first);
    show(&panel, &second);
    queue.roundtrip(&mut state).expect("shown");

    while let Ok(ask) = asked.recv() {
        let mut said = Vec::new();
        match ask {
            Ask::Scribble(color) => {
                fill(0, color, 0);
                fill(1, color, 255);
                fill(2, color, 0);
            }
            Ask::Globals => {
                let conn = Connection::from_socket(common::connect_socket(server)).expect("wrap");
                let (globals, _queue) = registry_queue_init::<Client>(&conn).expect("registry");
                globals.contents().with_list(|list| {
                    said.extend(list.iter().map(|global| global.interface.clone()));
                });
            }
            Ask::Commit(color) => {
                fill(2, color, 0);
                show(&window, &third);
                queue.roundtrip(&mut state).expect("still connected");
            }
            Ask::CommitOther(color) => {
                fill(3, color, 0);
                show(&window, &fourth);
                queue.roundtrip(&mut state).expect("still connected");
            }
            Ask::CommitPixel(color) => {
                let [r, g, b, a] = color.map(|part| u32::from(part) * 0x0101_0101);
                let pixel = pixels.create_u32_rgba_buffer(r, g, b, a, &qh, ());
                viewport.set_destination(W as i32, H as i32);
                show(&window, &pixel);
                pixel.destroy();
                queue.roundtrip(&mut state).expect("still connected");
            }
            Ask::Forget => {
                third.destroy();
                third = buffer(2, wl_shm::Format::Xrgb8888);
                window.commit();
                queue.roundtrip(&mut state).expect("still connected");
            }
            Ask::CommitDmabuf => {
                let dmabuf = dmabuf.as_ref().expect("bound while it was there");
                let params = dmabuf.create_params(&qh, ());
                params.add(file.as_fd(), 0, 0, W * 4, 0, 0);
                let buffer = params.create_immed(
                    W as i32,
                    H as i32,
                    u32::from_le_bytes(*b"XR24"),
                    zwp_linux_buffer_params_v1::Flags::empty(),
                    &qh,
                    (),
                );
                show(&window, &buffer);
                queue.roundtrip(&mut state).expect("still connected");
            }
            Ask::Ping => {
                queue.roundtrip(&mut state).expect("still connected");
            }
        }
        if answer.send(said).is_err() {
            break;
        }
    }
    let _ = std::fs::remove_file(shm_path);
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Client {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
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

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Client {
    fn event(
        _: &mut Self,
        surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            surface.ack_configure(serial);
        }
    }
}

delegate_noop!(Client: wl_compositor::WlCompositor);
delegate_noop!(Client: wl_shm_pool::WlShmPool);
delegate_noop!(Client: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(Client: wp_viewporter::WpViewporter);
delegate_noop!(Client: wp_viewport::WpViewport);
delegate_noop!(Client: wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(Client: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);
delegate_noop!(Client: ignore zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1);

// --- the compositor --------------------------------------------------------

/// Two outputs of 1280 by 720, side by side.
fn headless(renderer: &str) {
    common::headless_env();
    // SAFETY: every test here holds the guard, so nobody reads them meanwhile.
    unsafe {
        std::env::set_var("WLR_HEADLESS_OUTPUTS", "2");
        std::env::set_var("WLR_RENDERER", renderer);
        std::env::remove_var("WLR_RENDER_DRM_DEVICE");
        std::env::remove_var("WLR_RENDERER_ALLOW_SOFTWARE");
        std::env::remove_var("WLR_RENDERER_FORCE_SOFTWARE");
    }
}

/// Make [`RendererChoice::Auto`] fail, as on a machine whose GPU is gone.
fn no_gpu() {
    // SAFETY: as in `headless`.
    unsafe {
        std::env::set_var("WLR_RENDERER", "gles2");
        std::env::set_var("WLR_RENDER_DRM_DEVICE", "/nonexistent");
    }
}

/// A buffer of `color`, 32 by 32.
fn square(color: Color) -> Vec<u8> {
    color.repeat(32 * 32)
}

/// Put that and a rectangle on the first output and on the second. An output with
/// a single buffer shows the buffer itself and draws nothing.
fn decorate(runtime: &Runtime) {
    for output in [0, 1280] {
        let buffer = runtime.add_buffer(32, 32, &square(YELLOW)).expect("buffer");
        runtime.set_buffer_position(buffer, output + 300, 300);
        let rect = runtime.add_rect(32, 32, [1.0; 4]).expect("rect");
        runtime.set_rect_position(rect, output + 400, 300);
    }
}

/// Put a pink buffer in the scene of which only the scene keeps anything.
fn add_borrowed_buffer(runtime: &Runtime) {
    let allocator = runtime.allocator_ref().expect("graphics");
    let format = wlr::DrmFormat::new(
        wlr::FourCc(u32::from_le_bytes(*b"XR24")),
        [wlr::Modifier::LINEAR],
    );
    let buffer = allocator.create_buffer(32, 32, &format).expect("a buffer");
    {
        let mut mapped = buffer
            .begin_data_ptr_access(wlr::DataPtrAccess::WRITE)
            .expect("shared memory");
        let pixels = mapped.data_mut().expect("writable");
        for pixel in pixels.as_chunks_mut::<4>().0 {
            *pixel = shm_pixel(PINK, 0);
        }
    }
    let root = runtime.scene_root_node().expect("graphics");
    let node = runtime.create_scene_buffer(root, Some(&buffer));
    let node = node.expect("a buffer node");
    // Something to see if it stops being opaque.
    let behind = runtime.add_rect(32, 32, [1.0; 4]).expect("rect");
    runtime.set_rect_position(behind, 500, 300);
    runtime.lower_rect_to_bottom(behind);
    let placed = runtime.set_node_position(node, 500, 300);
    placed.expect("a live node");
}

struct Compositor<'d> {
    display: &'d Display,
    backend: Backend<'d>,
    runtime: Runtime,
}

impl<'d> Compositor<'d> {
    fn new(display: &'d Display) -> Compositor<'d> {
        let backend = Backend::autocreate(&display.event_loop()).expect("backend");
        Compositor {
            display,
            backend,
            runtime: Runtime::new().expect("runtime"),
        }
    }

    fn graphics(&self) {
        let made = self.runtime.init_graphics(self.display, &self.backend);
        made.expect("init_graphics");
    }

    /// Everything a client needs, and a client.
    fn with_client(&self) -> Rc<Idle> {
        let (runtime, display) = (&self.runtime, self.display);
        runtime.create_xdg_shell(display, 6).expect("xdg shell");
        runtime.create_layer_shell(display, 4).expect("layer shell");
        runtime.create_viewporter(display).expect("viewporter");
        let pixels = runtime.create_single_pixel_buffer_manager(display);
        pixels.expect("single pixels");
        let socket = display.add_socket_auto().expect("socket");
        Rc::new(Idle::spawn(&socket, GREEN, BLUE))
    }

    fn run(&self, app: &mut App) {
        let turns = Until::Turns(u32::MAX);
        let ran = self
            .backend
            .run_all(self.display, app, &self.runtime, turns);
        ran.expect("run_all");
        assert!(app.done, "the script came to its end in time");
    }

    fn end(self, client: Rc<Idle>) {
        // The server has to live while the client goes.
        Rc::into_inner(client).expect("the script is over").end();
    }
}

/// What does not come from a client, in every shot.
fn assert_decorated(app: &App, shot: usize) {
    assert_eq!(app.color(shot, 310, 310), YELLOW, "our own buffer");
    assert_eq!(app.color(shot, 410, 310), [255; 4], "a rectangle");
    assert_eq!(app.color(shot, 700, 600), BLACK, "nothing");
    let second = &app.shots[shot][1];
    assert_eq!(second.at(310, 310), YELLOW, "on the other output");
}

#[test]
fn windows_of_idle_clients_look_the_same_after_two_switches() {
    let _serial = common::headless_guard();
    headless("pixman");
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    decorate(&compositor.runtime);
    let client = compositor.with_client();

    let mut app = App::new(&compositor.runtime);
    app.windows_wanted = 2;
    for _ in 0..2 {
        app.step(|app| {
            let old = renderer_of(&app.runtime, app.outputs[0]);
            watch_destruction(old);
            app.replace(RendererChoice::Pixman);
            assert_eq!(
                renderer_of(&app.runtime, app.outputs[0]),
                old,
                "nothing changes under a running handler"
            );
        });
    }
    compositor.run(&mut app);

    assert_eq!(app.replaced, [RendererKind::Pixman; 2]);
    assert_eq!(DESTROYED.get(), 2, "nothing is left of the old ones");
    assert_eq!(app.shots.len(), 3);
    for shot in 0..3 {
        assert_decorated(&app, shot);
        assert_eq!(app.color(shot, 110, 110), GREEN, "the window, shot {shot}");
        assert_eq!(app.color(shot, 10, 10), BLUE, "the panel, shot {shot}");
    }
    assert_eq!(app.unmapped, 0);
    compositor.end(client);
}

#[test]
fn a_switch_from_renderer_lost_draws_what_the_clients_left() {
    let _serial = common::headless_guard();
    headless("pixman");
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    decorate(&compositor.runtime);
    let client = compositor.with_client();

    let mut app = App::new(&compositor.runtime);
    app.windows_wanted = 2;
    app.on_lost = Some(RendererChoice::Pixman);
    // Twice, as the listener has to follow the renderer.
    for color in [RED, PINK] {
        let client = Rc::clone(&client);
        app.step(move |app| {
            // Nothing can be read back from a lost GPU, so what is in the
            // client's memory now is what is shown.
            client.send(Ask::Scribble(color));
            client.answer();
            app.replacements_wanted += 1;
            lose(&app.runtime, app.outputs[0]);
        });
    }
    let commits = Rc::clone(&client);
    app.step(move |app| {
        app.commits_wanted = app.commits + 1;
        commits.send(Ask::Commit(GREEN));
    });
    compositor.run(&mut app);
    client.answer();

    assert_eq!((app.lost, app.replaced.len()), (2, 2));
    for shot in 0..4 {
        assert_decorated(&app, shot);
    }
    assert_eq!(app.color(0, 110, 110), GREEN);
    assert_eq!(app.color(1, 110, 110), RED);
    assert_eq!(app.color(1, 10, 10), RED);
    assert_eq!(app.color(2, 110, 110), PINK);
    assert_eq!(app.color(3, 110, 110), GREEN, "and it can go on drawing");
    assert_eq!(app.color(3, 10, 10), PINK);
    assert_eq!(app.unmapped, 0);
    compositor.end(client);
}

#[test]
fn a_renderer_that_cannot_be_made_changes_nothing() {
    let _serial = common::headless_guard();
    headless("pixman");
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    let runtime = &compositor.runtime;
    assert_eq!(runtime.renderer_kind(), None);
    let early = runtime.replace_renderer(RendererChoice::Pixman);
    assert!(matches!(early, Err(Error::Operation(_))), "{early:?}");

    // Neither does it at the start, so that there can be another attempt.
    no_gpu();
    let graphics = runtime.init_graphics(&display, &compositor.backend);
    assert_eq!(graphics, Err(Error::Create("wlr_renderer_autocreate")));
    let graphics =
        runtime.init_graphics_with(&display, &compositor.backend, RendererChoice::Pixman);
    assert_eq!(graphics, Ok(()), "whatever WLR_RENDERER says");
    assert_eq!(runtime.renderer_kind(), Some(RendererKind::Pixman));
    decorate(runtime);
    let client = compositor.with_client();

    let mut app = App::new(runtime);
    app.windows_wanted = 2;
    let commits = Rc::clone(&client);
    app.step(move |app| {
        let old = renderer_of(&app.runtime, app.outputs[0]);
        let failed = app.runtime.replace_renderer(RendererChoice::Auto);
        assert_eq!(failed, Err(Error::Create("wlr_renderer_autocreate")));
        assert_eq!(renderer_of(&app.runtime, app.outputs[0]), old);
        app.commits_wanted = app.commits + 1;
        commits.send(Ask::Commit(RED));
    });
    compositor.run(&mut app);
    client.answer();

    assert_eq!(app.replaced, []);
    assert_decorated(&app, 1);
    assert_eq!(app.color(1, 110, 110), RED, "the old one goes on working");
    assert_eq!(app.color(1, 10, 10), BLUE);
    compositor.end(client);
}

#[test]
fn outputs_that_come_during_and_after_a_switch_use_the_new_renderer() {
    let _serial = common::headless_guard();
    headless("pixman");
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    decorate(&compositor.runtime);

    fn plug_in(app: &App) {
        // SAFETY: the backend of a live output is live, and headless here, which
        // wlroots wraps in a multi backend that this output is not of itself.
        let output = unsafe {
            let backend = (*(*scene_output(&app.runtime, app.outputs[0])).output).backend;
            sys::wlr_headless_add_output(backend, 640, 480)
        };
        assert!(!output.is_null());
    }

    let mut app = App::new(&compositor.runtime);
    app.step(|app| {
        app.replace(RendererChoice::Pixman);
        plug_in(app);
    });
    app.step(|app| {
        plug_in(app);
        // Something for the first output to show.
        let buffer = app.runtime.add_buffer(32, 32, &square(RED)).expect("room");
        app.runtime.set_buffer_position(buffer, 600, 300);
    });
    app.step(|app| {
        let renderers = app.outputs.iter().map(|id| renderer_of(&app.runtime, *id));
        let renderers: Vec<_> = renderers.collect();
        assert_eq!(renderers.len(), 4);
        assert!(renderers.iter().all(|one| *one == renderers[0]));
        app.replace(RendererChoice::Pixman);
    });
    compositor.run(&mut app);
    assert_eq!(app.shots[3].len(), 4);
    assert_decorated(&app, 3);
    assert_eq!(app.color(3, 610, 310), RED);
}

#[test]
fn a_handler_that_destroys_an_output_waits_for_the_switch_to_end() {
    let _serial = common::headless_guard();
    headless("pixman");
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    decorate(&compositor.runtime);
    let mut app = App::new(&compositor.runtime);
    app.step(|app| {
        app.replace(RendererChoice::Pixman);
        app.destroys = Some(app.outputs[1]);
    });
    compositor.run(&mut app);
    assert_eq!(app.destroyed, Some(app.outputs[1]));
    assert_eq!(app.shots[1].len(), 1);
    assert_eq!(app.color(1, 310, 310), YELLOW);
}

/// The event loop goes on between two switches.
#[test]
fn renderers_that_are_lost_at_once_do_not_hold_up_the_clients() {
    let _serial = common::headless_guard();
    headless("pixman");
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    decorate(&compositor.runtime);
    let mut app = App::new(&compositor.runtime);
    app.on_lost = Some(RendererChoice::Pixman);
    app.step(|app| {
        app.losses_to_come = 9;
        app.replace(RendererChoice::Pixman);
        app.replacements_wanted += 9;
    });
    compositor.run(&mut app);
    assert_eq!((app.lost, app.replaced.len()), (9, 10));
    for three in app.replaced_at.windows(3) {
        assert!(three[0] < three[2], "{:?}", app.replaced_at);
    }
    assert_decorated(&app, 1);
}

/// As after a switch from a GPU that drew 16-bit floats, which pixman does not.
#[test]
fn an_output_in_a_format_that_is_not_known_any_more_gets_the_usual_one() {
    let _serial = common::headless_guard();
    headless("pixman");
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    decorate(&compositor.runtime);
    fn format(app: &App, output: usize) -> *mut u32 {
        let scene_output = scene_output(&app.runtime, app.outputs[output]);
        // SAFETY: a live scene output's output is live.
        unsafe { &raw mut (*(*scene_output).output).render_format }
    }
    let known = u32::from_le_bytes(*b"XR30");
    let mut app = App::new(&compositor.runtime);
    app.step(move |app| {
        // SAFETY: as above. Nothing is drawn before the switch.
        unsafe {
            format(app, 0).write(u32::from_le_bytes(*b"AB4H"));
            format(app, 1).write(known);
        }
        app.replace(RendererChoice::Pixman);
    });
    app.step(move |app| {
        // SAFETY: as above.
        unsafe {
            assert_eq!(format(app, 0).read(), u32::from_le_bytes(*b"XR24"));
            assert_eq!(format(app, 1).read(), known);
        }
        let buffer = app.runtime.add_buffer(32, 32, &square(RED)).expect("room");
        app.runtime.set_buffer_position(buffer, 600, 300);
    });
    compositor.run(&mut app);
    assert_decorated(&app, 1);
}

/// A buffer that the consumer gave to the scene and let go of, and the cursor.
#[test]
fn the_cursor_and_borrowed_buffers_are_shown_again() {
    let _serial = common::headless_guard();
    headless("pixman");
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    let runtime = &compositor.runtime;
    decorate(runtime);
    runtime.create_seat(&display, "seat0").expect("seat");
    runtime.set_cursor_shape(CursorShape::Text);
    add_borrowed_buffer(runtime);

    let mut app = App::new(runtime);
    app.on_lost = Some(RendererChoice::Pixman);
    app.step(|app| {
        // The headless backend says that it has a plane for the cursor. Drawn
        // into the frame instead, it can be seen.
        // SAFETY: the output of a live scene output is live.
        unsafe {
            let output = (*scene_output(&app.runtime, app.outputs[0])).output;
            sys::wlr_output_lock_software_cursors(output, true);
        }
        app.runtime.warp_cursor(200.0, 200.0);
        let buffer = app.runtime.add_buffer(32, 32, &square(RED)).expect("room");
        app.runtime.set_buffer_position(buffer, 600, 300);
    });
    app.step(|app| {
        app.replace(RendererChoice::Pixman);
    });
    app.step(|app| {
        app.replacements_wanted += 1;
        lose(&app.runtime, app.outputs[0]);
    });
    compositor.run(&mut app);

    let cursor = |shot: usize| app.shots[shot][0].part(180, 180, 40, 40);
    assert!(
        cursor(1).iter().any(|color| *color != BLACK),
        "a cursor is drawn"
    );
    assert!(cursor(1) == cursor(2), "the same after a switch");
    assert!(cursor(1) == cursor(3), "and after a loss");
    for shot in 0..4 {
        assert_eq!(app.color(shot, 510, 310), PINK, "shot {shot}");
    }
    assert_eq!(runtime.cursor_shape(), Some(CursorShape::Text));
}

/// A view of the old renderer and allocator is good for as long as Rust says.
#[test]
fn what_was_lent_out_outlives_a_switch() {
    let _serial = common::headless_guard();
    headless("pixman");
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    decorate(&compositor.runtime);
    let runtime = &compositor.runtime;
    let renderer = runtime.renderer_ref().expect("graphics");
    let allocator = runtime.allocator_ref().expect("graphics");
    let formats = renderer.texture_formats(wlr::BufferCaps::DATA_PTR);
    let known = formats.expect("formats").len();

    let mut app = App::new(runtime);
    app.step(|app| {
        app.replace(RendererChoice::Pixman);
    });
    compositor.run(&mut app);
    assert_decorated(&app, 1);

    assert_eq!(renderer.kind(), RendererKind::Pixman);
    assert_eq!(formats.expect("formats").len(), known);
    let format = wlr::DrmFormat::new(
        wlr::FourCc(u32::from_le_bytes(*b"XR24")),
        [wlr::Modifier::LINEAR],
    );
    let buffer = allocator.create_buffer(8, 8, &format).expect("a buffer");
    assert_eq!(buffer.width(), 8);
    assert_ne!(
        runtime.renderer_ref().expect("graphics").as_ptr(),
        renderer.as_ptr()
    );
}

/// One that is asked for before or between runs waits for the next, and only the
/// last counts.
#[test]
fn a_switch_outside_of_a_run_happens_in_the_next_one() {
    let _serial = common::headless_guard();
    headless("pixman");
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    decorate(&compositor.runtime);
    let runtime = &compositor.runtime;
    for _ in 0..3 {
        let kind = runtime.replace_renderer(RendererChoice::Auto);
        assert_eq!(kind, Ok(RendererKind::Pixman));
    }
    let mut app = App::new(runtime);
    app.replacements_wanted = 1;
    compositor.run(&mut app);
    assert_eq!(app.replaced.len(), 1);
    assert_decorated(&app, 0);
    // And one that no run comes for is freed with the runtime.
    runtime.replace_renderer(RendererChoice::Auto).expect("one");
}

// --- OpenGL ----------------------------------------------------------------

/// A second renderer, an OpenGL one that draws on the CPU, for the clients'
/// textures only.
///
/// It takes no GPU, no render node, and nothing else that a machine may not have
/// but the drivers. It has no buffers to draw an output into, so those stay with
/// pixman, and nothing may be drawn as long as the two are mixed. That is the
/// state a switch finds: textures of the renderer that goes.
struct Foreign {
    renderer: *mut sys::wlr_renderer,
    /// That of the client's window.
    surface: *mut sys::wlr_surface,
}

impl Foreign {
    /// `None` where there is no OpenGL. Leaves the outputs alone if there is.
    fn new(app: &mut App) -> Option<Foreign> {
        // SAFETY: as in `headless`, and the backend of a live output is live.
        let renderer = unsafe {
            std::env::set_var("WLR_RENDERER", "gles2");
            std::env::set_var("WLR_RENDERER_FORCE_SOFTWARE", "1");
            let output = (*scene_output(&app.runtime, app.outputs[0])).output;
            sys::wlr_renderer_autocreate((*output).backend)
        };
        if renderer.is_null() {
            assert!(
                ["WLR_REQUIRE_GL", "WLR_REQUIRE_DRM"].map(std::env::var_os) == [None, None],
                "this needs OpenGL, if only on the CPU"
            );
            eprintln!("skipping: no OpenGL here");
            return None;
        }
        app.paused = true;
        // SAFETY: the window is there, and its compositor is live. Nothing is
        // drawn while paused.
        let surface = window_surface(app);
        unsafe { sys::wlr_compositor_set_renderer((*surface).compositor, renderer) };
        Some(Foreign { renderer, surface })
    }

    /// Leave the node at a point as if it had been drawn with this renderer: a
    /// GPU has a copy of the pixels, so the scene lets go of the buffer, and with
    /// that nobody of wlroots' holds it.
    fn upload_node(&self, app: &App, x: f64, y: f64) {
        let node = buffer_node(app, x, y);
        // SAFETY: as `scene_buffer_set_texture`, on a node that has been drawn, so
        // that its listener is linked to the renderer of its texture. The scene
        // finds it as it would after its own upload.
        unsafe {
            let texture = sys::wlr_texture_from_buffer(self.renderer, (*node).buffer);
            assert!(!texture.is_null());
            let private = &raw mut (*node).WLR_PRIVATE;
            let link = &raw const (*private).renderer_destroy.link;
            let (prev, next) = ((*link).prev, (*link).next);
            (*prev).next = next;
            (*next).prev = prev;
            let old = std::mem::replace(&mut (*private).texture, texture);
            sys::wl_signal_add(
                &raw mut (*self.renderer).events.destroy,
                &raw mut (*private).renderer_destroy,
            );
            // The CPU renderer's held the buffer.
            sys::wlr_texture_destroy(old);
        }
    }

    /// Whether the client's window is one of its textures.
    fn holds_the_window(&self) -> bool {
        // SAFETY: the window is there. Its buffer is null or live, and so is the
        // texture of that.
        unsafe {
            let buffer = (*self.surface).buffer;
            if buffer.is_null() {
                return false;
            }
            assert!(!(*buffer).texture.is_null());
            (*(*buffer).texture).renderer == self.renderer
        }
    }
}

/// The buffer node at a point of the first output.
fn buffer_node(app: &App, x: f64, y: f64) -> *mut sys::wlr_scene_buffer {
    // SAFETY: the scene of a live scene output is live, and what is found in it
    // is checked before it is taken for more than a node.
    unsafe {
        let scene = (*scene_output(&app.runtime, app.outputs[0])).scene;
        let root = &raw mut (*scene).tree.node;
        let node = sys::wlr_scene_node_at(root, x, y, &mut 0.0, &mut 0.0);
        assert!(!node.is_null());
        let kind = sys::wlr_scene_node_type::WLR_SCENE_NODE_BUFFER;
        assert_eq!((*node).type_, kind);
        sys::wlr_scene_buffer_from_node(node)
    }
}

/// The surface of the client's window.
fn window_surface(app: &App) -> *mut sys::wlr_surface {
    // SAFETY: the node is live.
    unsafe {
        let surface = sys::wlr_scene_surface_try_from_buffer(buffer_node(app, 110.0, 110.0));
        assert!(!surface.is_null());
        (*surface).surface
    }
}

impl Drop for Foreign {
    fn drop(&mut self) {
        // SAFETY: made here, and nothing uses it any more: wlroots asserts that
        // nobody listens.
        unsafe { sys::wlr_renderer_destroy(self.renderer) };
    }
}

/// What the window's client did before the switch to the CPU, and what is to be
/// seen of the window then: `None` for nothing but what is behind it.
struct Case {
    lost: bool,
    /// Each comes with one commit of the window, by when it is one of OpenGL's
    /// textures.
    asks: Vec<Ask>,
    window: Option<Color>,
}

fn from_an_opengl_texture(case: Case) {
    let _serial = common::headless_guard();
    headless("pixman");
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    compositor.graphics();
    let runtime = &compositor.runtime;
    decorate(runtime);
    add_borrowed_buffer(runtime);
    // Hidden by the window, which covers it to the pixel.
    let behind = runtime.add_rect(W as i32, H as i32, [1.0; 4]);
    let behind = behind.expect("a rectangle");
    runtime.set_rect_position(behind, 100, 100);
    runtime.lower_rect_to_bottom(behind);
    let client = compositor.with_client();

    let Case { lost, asks, window } = case;
    let pixel = matches!(asks.last(), Some(Ask::CommitPixel(_)));
    let mut app = App::new(runtime);
    app.windows_wanted = 2;
    let ask = Rc::clone(&client);
    app.step(move |app| {
        let Some(opengl) = Foreign::new(app) else {
            app.fresh = true;
            return;
        };
        app.opengl = Some(opengl);
        for one in asks {
            let ask = Rc::clone(&ask);
            app.step(move |app| {
                app.commits_wanted = app.commits + 1;
                ask.send(one);
                let ask = Rc::clone(&ask);
                app.script.push_front(Box::new(move |_| {
                    ask.answer();
                }));
            });
        }
        app.step(move |app| {
            let opengl = app.opengl.as_ref().expect("made above");
            assert!(opengl.holds_the_window());
            opengl.upload_node(app, 310.0, 310.0);
            opengl.upload_node(app, 510.0, 310.0);
            // It got its buffer back and draws the next frame into it.
            ask.send(Ask::Scribble(RED));
            ask.answer();
            if lost {
                app.on_lost = Some(RendererChoice::Pixman);
                app.replacements_wanted += 1;
                lose(&app.runtime, app.outputs[0]);
            } else {
                app.replace(RendererChoice::Pixman);
            }
            app.step(move |app| {
                // A move has the scene find out anew what is hidden behind it.
                // SAFETY: the nodes are live.
                unsafe {
                    if !lost {
                        let borrowed = buffer_node(app, 510.0, 310.0);
                        sys::wlr_scene_node_set_position(&raw mut (*borrowed).node, 510, 300);
                    }
                    if window.is_some() {
                        let node = buffer_node(app, 110.0, 110.0);
                        sys::wlr_scene_buffer_set_opacity(node, 0.5);
                        if pixel {
                            // As in a node that is made only now, for which the
                            // scene has not remembered the colour.
                            assert!(!(*node).buffer.is_null(), "still shown");
                            let buffer = sys::wlr_buffer_lock((*node).buffer);
                            sys::wlr_scene_buffer_set_buffer(node, std::ptr::null_mut());
                            sys::wlr_scene_buffer_set_buffer(node, buffer);
                            sys::wlr_buffer_unlock(buffer);
                        }
                    }
                }
                let more = app.runtime.add_buffer(32, 32, &square(GREY)).expect("room");
                app.runtime.set_buffer_position(more, 600, 300);
            });
        });
    });
    compositor.run(&mut app);
    if app.replaced.is_empty() {
        compositor.end(client);
        return;
    }

    let [.., switched, faded] = app.shots.as_slice() else {
        panic!("two shots since the switch");
    };
    let (switched, faded) = (&switched[0], &faded[0]);
    assert_decorated(&app, app.shots.len() - 2);
    // The scene had let go of this one for good. A GPU that is gone had the only
    // copy.
    let borrowed = if lost { WHITE } else { PINK };
    assert_eq!(switched.at(510, 310), borrowed);
    if !lost {
        assert_eq!(faded.at(515, 310), PINK, "opaque wherever it is");
    }
    assert_eq!(switched.at(110, 110), window.unwrap_or(WHITE));
    // What the client left in the bytes that its format has no use for would show
    // what is behind.
    if let Some(window) = window {
        // In the middle, as a single pixel is blurred towards the edges.
        let middle = faded.at(100 + W / 2, 100 + H / 2);
        for (shown, full) in std::iter::zip(middle, window).take(3) {
            let half = i32::from(full) / 2 + 127;
            assert!((i32::from(shown) - half).abs() <= 4, "{shown} of {full}");
        }
    }
    // Pixman's textures are the client's memory, which it was not given back.
    assert_eq!(switched.at(10, 10), RED);
    assert_eq!(app.unmapped, 0);

    // Nothing is new from here on, and so nothing is drawn.
    let quiet = |what: &str| {
        let mut app = App::new(&compositor.runtime);
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            let turn = Until::Turns(1);
            let ran = compositor
                .backend
                .run_all(&display, &mut app, &compositor.runtime, turn);
            ran.expect("run_all");
        }
        assert!(app.frames <= 2, "{} frames after {what}", app.frames);
    };
    quiet("the switch");
    client.send(Ask::Forget);
    quiet("a commit without a buffer");
    client.answer();
    compositor.end(client);
}

/// The client may be half way through its next frame, in the very memory that the
/// texture was made from, so that is not what is to be shown.
#[test]
fn an_opengl_texture_is_read_back() {
    from_an_opengl_texture(Case {
        lost: false,
        asks: vec![Ask::Commit(PINK)],
        window: Some(PINK),
    });
}

/// The scene asks the client's buffer whether it is opaque, and one that is gone
/// says no.
#[test]
fn a_window_whose_buffer_is_gone_stays_opaque() {
    from_an_opengl_texture(Case {
        lost: false,
        asks: vec![Ask::Commit(PINK), Ask::Forget],
        window: Some(PINK),
    });
}

/// Unless there is nobody left to ask.
#[test]
fn a_lost_opengl_texture_is_made_from_the_clients_memory() {
    from_an_opengl_texture(Case {
        lost: true,
        asks: vec![Ask::Commit(PINK)],
        window: Some(RED),
    });
}

/// The second goes into the texture that was made from the first, and only that
/// one is known to wlroots.
#[test]
fn the_newest_of_two_buffers_is_what_a_lost_texture_is_made_from() {
    from_an_opengl_texture(Case {
        lost: true,
        asks: vec![Ask::Commit(PINK), Ask::CommitOther(BLUE)],
        window: Some(BLUE),
    });
}

/// A client may destroy this kind of buffer at once and count on its colour.
#[test]
fn a_window_of_a_single_pixel_keeps_its_colour() {
    from_an_opengl_texture(Case {
        lost: true,
        asks: vec![Ask::CommitPixel(BLUE)],
        window: Some(BLUE),
    });
}

#[test]
fn a_window_with_nothing_left_of_it_is_not_drawn_over_and_over() {
    from_an_opengl_texture(Case {
        lost: true,
        asks: vec![Ask::Commit(PINK), Ask::Forget],
        window: None,
    });
}

// --- on a render node ------------------------------------------------------

/// Initialise graphics with OpenGL, or say that it cannot be tested here.
///
/// The convention of `render_sync.rs`: `WLR_REQUIRE_DRM=1` makes it a failure.
fn gles2_graphics(compositor: &Compositor<'_>, what: &str) -> bool {
    // SAFETY: as in `headless`.
    unsafe { std::env::set_var("WLR_RENDERER_ALLOW_SOFTWARE", "1") };
    let made = compositor
        .runtime
        .init_graphics(compositor.display, &compositor.backend);
    if let Err(error) = made {
        assert!(
            std::env::var_os("WLR_REQUIRE_DRM").is_none(),
            "{what} needs OpenGL on a render node: {error}"
        );
        eprintln!("skipping {what}: no OpenGL on a render node ({error})");
        return false;
    }
    let kind = compositor.runtime.renderer_kind();
    assert_eq!(kind, Some(RendererKind::Gles2));
    true
}

const DMABUF: &str = "zwp_linux_dmabuf_v1";

/// From the GPU to the CPU and back, with a client that uses shared memory and
/// then tries a dmabuf.
#[test]
fn from_opengl_to_the_cpu_and_back() {
    let _serial = common::headless_guard();
    headless("gles2");
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    if !gles2_graphics(&compositor, "a switch from OpenGL") {
        return;
    }
    decorate(&compositor.runtime);
    let client = compositor.with_client();

    let mut app = App::new(&compositor.runtime);
    app.windows_wanted = 2;
    let ask = Rc::clone(&client);
    app.step(move |app| {
        ask.send(Ask::Scribble(RED));
        ask.answer();
        assert_eq!(app.replace(RendererChoice::Pixman), RendererKind::Pixman);
        // Answered once the server goes on, after the switch or before it.
        ask.send(Ask::Ping);
    });
    let ask = Rc::clone(&client);
    app.step(move |app| {
        ask.answer();
        app.commits_wanted = app.commits + 1;
        ask.send(Ask::CommitDmabuf);
        // Its frame shows nothing new, so there has to be something that does.
        let buffer = app.runtime.add_buffer(32, 32, &square(GREY)).expect("room");
        app.runtime.set_buffer_position(buffer, 600, 300);
    });
    let ask = Rc::clone(&client);
    app.step(move |app| {
        ask.answer();
        app.commits_wanted = app.commits + 1;
        ask.send(Ask::Commit(PINK));
    });
    let ask = Rc::clone(&client);
    app.step(move |app| {
        ask.answer();
        assert_eq!(app.replace(RendererChoice::Auto), RendererKind::Gles2);
        ask.send(Ask::Ping);
    });
    compositor.run(&mut app);
    client.answer();

    assert_eq!(app.replaced, [RendererKind::Pixman, RendererKind::Gles2]);
    for shot in 0..5 {
        assert_decorated(&app, shot);
        assert_eq!(app.color(shot, 10, 10), BLUE, "the panel, shot {shot}");
    }
    assert_eq!(app.color(0, 110, 110), GREEN);
    assert_eq!(app.color(1, 110, 110), GREEN, "read back from the GPU");
    // It cannot be shown. wlroots kept the last contents until 0.20.3.
    // SAFETY: only returns a number.
    let keeps_contents = unsafe { sys::wlr_version_get_micro() } < 3;
    let window = if keeps_contents { GREEN } else { BLACK };
    assert_eq!(app.color(2, 110, 110), window);
    assert_eq!(app.color(2, 610, 310), GREY);
    assert_eq!(app.color(3, 110, 110), PINK, "shared memory can");
    assert_eq!(app.color(4, 110, 110), PINK, "uploaded to the GPU");
    assert_eq!(app.unmapped, 0);
    compositor.end(client);
}

/// The same after a loss, with nothing to read back, and what a client that
/// starts later is offered.
#[test]
fn from_a_lost_opengl_to_the_cpu() {
    let _serial = common::headless_guard();
    headless("gles2");
    common::isolated_runtime_dir();
    let display = Display::new().expect("display");
    let compositor = Compositor::new(&display);
    if !gles2_graphics(&compositor, "a switch from a lost OpenGL") {
        return;
    }
    decorate(&compositor.runtime);
    let client = compositor.with_client();

    let mut app = App::new(&compositor.runtime);
    app.windows_wanted = 2;
    app.on_lost = Some(RendererChoice::Pixman);
    let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
    // Asked in one step and answered by the next, as the server has to run.
    let more = |app: &mut App, x| {
        let buffer = app.runtime.add_buffer(32, 32, &square(GREY)).expect("room");
        app.runtime.set_buffer_position(buffer, x, 600);
    };
    let ask = Rc::clone(&client);
    app.step(move |app| {
        ask.send(Ask::Globals);
        more(app, 100);
    });
    let (ask, globals) = (Rc::clone(&client), Rc::clone(&seen));
    app.step(move |app| {
        // It may still be waiting: give the server a turn at a time.
        more(app, 200);
        poll(app, ask, globals, |ask, app| {
            ask.send(Ask::Scribble(RED));
            ask.answer();
            app.replacements_wanted += 1;
            lose(&app.runtime, app.outputs[0]);
        });
    });
    compositor.run(&mut app);
    assert_eq!(app.replaced, [RendererKind::Pixman]);

    let last = app.shots.len() - 1;
    assert_decorated(&app, last);
    assert_eq!(app.color(last, 110, 110), RED, "from its shared memory");
    assert_eq!(app.color(last, 10, 10), RED);
    assert_eq!(app.unmapped, 0);

    let mut app = App::new(&compositor.runtime);
    // No output is announced to a second run, and nothing drawn: only serve.
    client.send(Ask::Globals);
    app.deadline = Instant::now() + Duration::from_secs(20);
    let turns = Until::Turns(1);
    let after = loop {
        let ran = compositor
            .backend
            .run_all(&display, &mut app, &compositor.runtime, turns);
        ran.expect("run_all");
        if let Ok(after) = client.answers.try_recv() {
            break after;
        }
        assert!(Instant::now() < app.deadline, "the client answers");
    };
    let before = seen.borrow();
    assert!(before.iter().any(|name| name == DMABUF), "{before:?}");
    assert!(!after.iter().any(|name| name == DMABUF), "{after:?}");
    assert!(after.iter().any(|name| name == "wl_shm"), "{after:?}");
    compositor.end(client);
}

/// Go on to `then` once the client has answered, taking turns until it has.
fn poll(
    app: &mut App,
    client: Rc<Idle>,
    seen: Rc<std::cell::RefCell<Vec<String>>>,
    then: impl FnOnce(&Idle, &mut App) + 'static,
) {
    if let Ok(answer) = client.answers.try_recv() {
        *seen.borrow_mut() = answer;
        then(&client, app);
        return;
    }
    app.script.push_front(Box::new(move |app| {
        let buffer = app.runtime.add_buffer(1, 1, &GREY).expect("room");
        app.runtime.set_buffer_position(buffer, 0, 700);
        poll(app, client, seen, then);
    }));
}
