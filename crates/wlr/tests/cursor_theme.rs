//! Another cursor theme while a compositor runs: what is on two outputs of
//! different scale, before and after, with cursors that are animated. wlroots
//! holds on to images of the old theme and to timers for the next ones, so a
//! theme that is freed too early shows here.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use wlr::{Backend, CursorShape, Display, Output, OutputId, Runtime, Until};
use wlr_sys as sys;

/// Red, green and blue.
type Color = [u8; 3];

const RED: Color = [200, 0, 0];
const YELLOW: Color = [200, 200, 0];
const GREEN: Color = [0, 200, 0];
const BLUE: Color = [0, 0, 200];

/// How long each picture of a cursor is there.
const DELAY: u32 = 20;

/// An xcursor file that shows `colors` in turn, in squares of 24 and 48.
fn animated(colors: [Color; 2]) -> Vec<u8> {
    const IMAGE: u32 = 0xfffd_0002;
    let images: Vec<(u32, Color)> = [24, 48]
        .into_iter()
        .flat_map(|size| colors.map(|color| (size, color)))
        .collect();
    let count = images.len() as u32;
    let mut words = vec![0x7275_6358, 16, 0x1_0000, count];
    let mut at = 16 + 12 * count;
    for (size, _) in &images {
        words.extend([IMAGE, *size, at]);
        at += 36 + size * size * 4;
    }
    for (size, [r, g, b]) in images {
        words.extend([36, IMAGE, size, 1, size, size, 0, 0, DELAY]);
        let pixel = u32::from_be_bytes([255, r, g, b]);
        words.extend(std::iter::repeat_n(pixel, (size * size) as usize));
    }
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn scene_output(runtime: &Runtime, output: OutputId) -> *mut sys::wlr_scene_output {
    let id = runtime.scene_output(output).expect("in the scene");
    let raw = runtime.with_scene_output(id, |output| output.as_ptr());
    raw.expect("a live scene output")
}

/// Draw `output` as a compositor does, and count its pixels of `color`, for each
/// of `colors`. `None` if there is nothing new to show.
fn draw(runtime: &Runtime, output: OutputId, colors: &[Color]) -> Option<Vec<usize>> {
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
        let mut counts = None;
        if sys::wlr_scene_output_build_state(raw, &raw mut state, std::ptr::null()) {
            let texture = sys::wlr_texture_from_buffer((*output).renderer, state.buffer);
            assert!(!texture.is_null(), "a frame can be read");
            let (width, height) = ((*texture).width, (*texture).height);
            let mut pixels = vec![0_u8; (width * height * 4) as usize];
            let mut options = std::mem::zeroed::<sys::wlr_texture_read_pixels_options>();
            options.data = pixels.as_mut_ptr().cast();
            options.format = u32::from_le_bytes(*b"AB24");
            options.stride = width * 4;
            assert!(sys::wlr_texture_read_pixels(texture, &raw const options));
            sys::wlr_texture_destroy(texture);
            assert!(sys::wlr_output_commit_state(output, &raw const state));
            let of = |color: &Color| {
                let pixels = pixels.as_chunks::<4>().0.iter();
                pixels.filter(|pixel| pixel[..3] == color[..]).count()
            };
            counts = Some(colors.iter().map(of).collect());
        }
        sys::wlr_output_state_finish(&raw mut state);
        counts
    }
}

/// The theme to take, if another, and where the cursor goes; then the output that
/// shows it, how large it is there, in pixels, and its colours.
type Step = (Option<&'static str>, f64, usize, usize, [Color; 2]);

struct App {
    runtime: Runtime,
    outputs: Vec<OutputId>,
    steps: Vec<Step>,
    /// Which of the colours the current step has shown.
    seen: [bool; 2],
    is_begun: bool,
    deadline: Instant,
}

impl App {
    fn begin(&mut self) {
        let (theme, x, ..) = self.steps[0];
        if let Some(theme) = theme {
            let set = self.runtime.set_cursor_theme(Some(theme), 24);
            set.expect("a theme");
        }
        self.runtime.warp_cursor(x, 100.0);
        self.seen = [false; 2];
        self.is_begun = true;
    }
}

impl wlr::OutputHandler for App {
    fn new_output(&mut self, output: &Output<'_>) {
        output.enable_with_preferred_mode().expect("a mode");
        self.runtime.init_output(output).expect("init_output");
        if !self.outputs.is_empty() {
            output.set_scale(2.0).expect("a scale");
        }
        self.outputs.push(output.id());
        output.schedule_frame();
    }

    fn frame(&mut self, output: &Output<'_>) {
        let all = [RED, YELLOW, GREEN, BLUE];
        let Some(counts) = draw(&self.runtime, output.id(), &all) else {
            return;
        };
        let Some((_, _, which, side, colors)) = self.steps.first().filter(|_| self.is_begun) else {
            return;
        };
        if self.outputs[*which] != output.id() {
            assert_eq!(counts, [0; 4], "it is on the other one");
            return;
        }
        for (color, count) in all.iter().zip(counts) {
            let Some(at) = colors.iter().position(|of| of == color) else {
                assert_eq!(count, 0, "{color:?} is of the theme before");
                continue;
            };
            if count > 0 {
                assert_eq!(count, side * side, "{color:?}");
                self.seen[at] = true;
            }
        }
    }
}

impl wlr::ToplevelHandler for App {}
impl wlr::SeatHandler for App {}
impl wlr::FdHandler for App {}

impl wlr::LoopHandler for App {
    fn should_stop(&mut self) -> bool {
        if self.outputs.len() == 2 && !self.is_begun {
            for output in &self.outputs {
                // The headless backend says that it has a plane for the cursor.
                // Drawn into the frame instead, it can be seen.
                // SAFETY: the output of a live scene output is live.
                unsafe {
                    let output = (*scene_output(&self.runtime, *output)).output;
                    sys::wlr_output_lock_software_cursors(output, true);
                }
            }
            self.begin();
        } else if self.seen == [true; 2] {
            self.steps.remove(0);
            self.seen = [false; 2];
            if !self.steps.is_empty() {
                self.begin();
            }
        }
        self.steps.is_empty() || Instant::now() > self.deadline
    }
}

fn theme(dir: &Path, name: &str, file: &[u8]) {
    let cursors = dir.join(name).join("cursors");
    std::fs::create_dir_all(&cursors).expect("a theme");
    std::fs::write(cursors.join("left_ptr"), file).expect("a cursor");
}

// Mutation check: do not apply the image again.
#[test]
fn an_animated_cursor_goes_on_in_another_theme() {
    let _serial = common::headless_guard();
    common::headless_env();
    let dir = std::env::temp_dir().join(format!("wlr-animated-{}", std::process::id()));
    theme(&dir, "default", &animated([RED, YELLOW]));
    theme(&dir, "Other", &animated([GREEN, BLUE]));
    // SAFETY: this is the only test of the program.
    unsafe {
        std::env::set_var("WLR_HEADLESS_OUTPUTS", "2");
        std::env::set_var("WLR_RENDERER", "pixman");
        std::env::set_var("XCURSOR_PATH", &dir);
    }
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    let graphics = runtime.init_graphics(&display, &backend);
    graphics.expect("graphics");
    runtime.create_seat(&display, "seat0").expect("seat");
    runtime.set_cursor_shape(CursorShape::Default);

    let (usual, other) = ([RED, YELLOW], [GREEN, BLUE]);
    let (first, second) = (100.0, 1280.0 + 100.0);
    let mut app = App {
        runtime: runtime.clone(),
        outputs: Vec::new(),
        steps: vec![
            (None, first, 0, 24, usual),
            (Some("Other"), first, 0, 24, other),
            (None, second, 1, 48, other),
            (Some("default"), second, 1, 48, usual),
            // Nothing goes on with the timer of the theme before.
            (Some("Other"), second, 1, 48, other),
            (None, first, 0, 24, other),
        ],
        seen: [false; 2],
        is_begun: false,
        deadline: Instant::now() + Duration::from_secs(20),
    };
    let ran = backend.run_all(&display, &mut app, &runtime, Until::Turns(u32::MAX));
    ran.expect("run_all");
    assert!(app.steps.is_empty(), "still to come: {:?}", app.steps);
    std::fs::remove_dir_all(&dir).expect("our own directory");
}
