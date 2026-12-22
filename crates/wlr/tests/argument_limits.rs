//! Arguments wlroots asserts on are refused before they reach it. An assertion
//! aborts the process, so these tests surviving is most of what they show.

mod common;
#[path = "common/format.rs"]
mod format;

use format::argb;
use wlr::{
    Allocator, Backend, Band, Box2D, CursorShape, DataPtrAccess, Display, Error, FourCc, Output,
    Renderer, Runtime, SceneOutputId, SceneOutputStateOptions, Swapchain, Until,
};

/// One more output than a scene can hold. Set in this binary's own `Once`, as
/// `output_layout.rs` does, so no other test sees it.
const OUTPUTS: usize = 65;

fn headless_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: every test here holds `common::headless_guard` throughout, and
    // the writes run once, before the display that reads them.
    ONCE.call_once(|| unsafe {
        std::env::set_var("WLR_BACKENDS", "headless");
        std::env::set_var("WLR_HEADLESS_OUTPUTS", OUTPUTS.to_string());
        std::env::set_var("WLR_RENDERER", "pixman");
    });
}

/// What a constructor taking a version is called with.
type Create = fn(&Runtime, &Display, u32) -> wlr::Result<()>;

#[test]
fn a_protocol_version_wlroots_does_not_implement_is_refused() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");

    let creators: [(&str, u32, Create); 10] = [
        ("xdg_shell", 7, Runtime::create_xdg_shell),
        ("layer_shell", 5, Runtime::create_layer_shell),
        ("tearing", 1, Runtime::create_tearing_control_manager),
        ("ext list", 1, Runtime::create_ext_foreign_toplevel_list),
        ("workspace", 1, Runtime::create_ext_workspace_manager),
        ("bell", 1, Runtime::create_xdg_system_bell),
        ("icon", 1, Runtime::create_xdg_toplevel_icon_manager),
        ("dialog", 1, Runtime::create_xdg_dialog_manager),
        ("tag", 1, Runtime::create_xdg_toplevel_tag_manager),
        ("fixes", 1, Runtime::create_fixes),
    ];
    for (name, newest, create) in creators {
        for version in [newest + 1, u32::MAX] {
            assert!(
                matches!(
                    create(&runtime, &display, version),
                    Err(Error::Operation(_))
                ),
                "{name} at version {version} is refused"
            );
        }
        // Only a refusal that created nothing leaves room for this, and it
        // shows the limit is not set below what wlroots takes.
        create(&runtime, &display, newest)
            .unwrap_or_else(|e| panic!("{name} at version {newest}: {e:?}"));
    }
}

#[test]
fn a_rect_with_a_negative_size_is_refused() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");

    let color = [0.0; 4];
    let rect = runtime.add_rect(4, 4, color).expect("rect");
    for (w, h) in [(-1, 4), (4, -1)] {
        assert!(matches!(
            runtime.add_rect(w, h, color),
            Err(Error::Operation(_))
        ));
        assert!(matches!(
            runtime.add_rect_in_band(Band::Top, w, h, color),
            Err(Error::Operation(_))
        ));
        assert_eq!(runtime.set_rect_size(rect, w, h), None);
    }
    assert_eq!(
        runtime.set_rect_size(rect, 0, 0),
        Some(()),
        "zero is a size"
    );
}

#[test]
fn a_scene_refuses_a_65th_output_until_one_leaves() {
    let _serial = common::headless_guard();
    headless_env();

    struct App {
        runtime: Runtime,
        announced: usize,
        last_added: Option<SceneOutputId>,
        init_refused: usize,
        add_refused: usize,
        added_into_the_gap: bool,
    }
    impl wlr::OutputHandler for App {
        fn new_output(&mut self, output: &wlr::Output<'_>) {
            self.announced += 1;
            if self.announced < OUTPUTS {
                let added = self.runtime.add_scene_output(output.id());
                self.last_added = Some(added.expect("there is room"));
                return;
            }
            self.init_refused += usize::from(matches!(
                self.runtime.init_output(output),
                Err(Error::Operation(_))
            ));
            self.add_refused += usize::from(self.runtime.add_scene_output(output.id()).is_none());
            let leaving = self.last_added.expect("64 were added");
            self.runtime
                .destroy_scene_output(leaving)
                .expect("a live scene output");
            self.added_into_the_gap = self.runtime.init_output(output).is_ok();
        }
    }
    impl wlr::ToplevelHandler for App {}
    impl wlr::SeatHandler for App {}
    impl wlr::FdHandler for App {}
    impl wlr::LoopHandler for App {}

    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    let mut app = App {
        runtime: runtime.clone(),
        announced: 0,
        last_added: None,
        init_refused: 0,
        add_refused: 0,
        added_into_the_gap: false,
    };
    backend
        .run_all(&display, &mut app, &runtime, Until::Turns(4))
        .expect("run_all");

    assert_eq!(app.announced, OUTPUTS);
    assert_eq!((app.init_refused, app.add_refused), (1, 1));
    assert!(app.added_into_the_gap, "the limit is on those present");
}

/// Runs `probe` on the first output announced. It must not panic, which would
/// abort through C, so it records what the test asserts.
struct Probe<F>(Option<F>);
impl<F: FnOnce(&Output<'_>)> wlr::OutputHandler for Probe<F> {
    fn new_output(&mut self, output: &Output<'_>) {
        if let Some(probe) = self.0.take() {
            probe(output);
        }
    }
}
impl<F> wlr::ToplevelHandler for Probe<F> {}
impl<F> wlr::SeatHandler for Probe<F> {}
impl<F> wlr::FdHandler for Probe<F> {}
impl<F> wlr::LoopHandler for Probe<F> {}

fn on_an_output<T>(
    display: &Display,
    backend: &Backend<'_>,
    runtime: &Runtime,
    probe: impl FnOnce(&Output<'_>) -> T,
) -> T {
    let mut seen = None;
    let mut app = Probe(Some(|output: &Output<'_>| seen = Some(probe(output))));
    backend
        .run_all(display, &mut app, runtime, Until::Turns(2))
        .expect("run_all");
    seen.expect("an output was announced")
}

#[test]
fn a_node_without_a_client_surface_has_nothing_to_clip() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");

    let rect = runtime.add_rect(4, 4, [0.0; 4]).expect("rect");
    let buffer = runtime.add_buffer(1, 1, &[0; 4]).expect("buffer");
    let tree = runtime.create_tree_in_band(Band::Top).expect("tree");
    let nested = runtime.create_tree_under(tree).expect("nested tree");
    let nodes = [
        ("rect", runtime.rect_node(rect).expect("rect node")),
        ("buffer", runtime.buffer_node(buffer).expect("buffer node")),
        ("empty tree", nested),
        ("tree of an empty tree", tree),
        ("whole scene", runtime.scene_root_node().expect("root")),
    ];
    for (name, node) in nodes {
        for clip in [None, Some(Box2D::new(0, 0, 4, 4))] {
            assert_eq!(runtime.set_subsurface_tree_clip(node, clip), None, "{name}");
        }
    }
}

#[test]
fn an_output_is_not_renamed_once_clients_can_see_it() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");

    let (before, init, after, name) = on_an_output(&display, &backend, &runtime, |output| {
        (
            output.set_name("before"),
            runtime.init_output(output),
            output.set_name("after"),
            output.name(),
        )
    });
    assert_eq!((before, init), (Ok(()), Ok(())));
    assert!(matches!(after, Err(Error::Operation(_))));
    assert_eq!(name.as_deref(), Some("before"));
}

#[test]
fn an_output_unlocked_more_often_than_locked_stays_unlocked() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");

    // Software cursors only count against scan-out while a cursor is shown, so
    // for them surviving is the whole test.
    let (locked, unlocked) = on_an_output(&display, &backend, &runtime, |output| {
        output.lock_software_cursors(false);
        output.lock_software_cursors(true);
        output.lock_software_cursors(false);
        output.lock_software_cursors(false);
        output.lock_attach_render(false);
        output.lock_attach_render(true);
        let locked = !output.is_direct_scanout_allowed();
        output.lock_attach_render(false);
        output.lock_attach_render(false);
        (locked, output.is_direct_scanout_allowed())
    });
    assert!(locked, "the lock between the unlocks counts");
    assert!(unlocked);
}

#[test]
fn an_output_cursor_takes_no_image_that_cannot_be_drawn() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    let renderer = Renderer::pixman().expect("renderer");
    let allocator = Allocator::autocreate(&backend, &renderer).expect("allocator");
    let buffer = allocator.create_buffer(8, 8, &argb()).expect("buffer");

    let enabled = on_an_output(&display, &backend, &runtime, |output| {
        let mut cursor = output.create_cursor()?;
        cursor.set_buffer(&buffer, 0, 0);
        let without_renderer = cursor.is_enabled();
        runtime.init_output(output).ok()?;
        let mapping = buffer.begin_data_ptr_access(DataPtrAccess::READ)?;
        cursor.set_buffer(&buffer, 0, 0);
        let while_mapped = cursor.is_enabled();
        drop(mapping);
        cursor.set_buffer(&buffer, 0, 0);
        let drawable = cursor.is_enabled();
        cursor.destroy();
        Some((without_renderer, while_mapped, drawable))
    });
    assert_eq!(enabled, Some((false, false, true)));
}

#[test]
fn an_output_mode_with_a_negative_size_is_refused() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");

    let (ready, results, size, valid) = on_an_output(&display, &backend, &runtime, |output| {
        let ready = runtime
            .init_output(output)
            .and_then(|()| output.enable_with_preferred_mode());
        let results = [(-1, 600), (800, -1)].map(|(width, height)| {
            let mut state = output.state();
            state.set_custom_mode(width, height, 0);
            (output.set_mode(width, height, 0), state.commit())
        });
        let size = output.size();
        (ready, results, size, output.set_mode(800, 600, 0))
    });
    assert_eq!(ready, Ok(()));
    for (one_shot, staged) in results {
        assert!(matches!(one_shot, Err(Error::Operation(_))));
        assert!(matches!(staged, Err(Error::Operation(_))));
    }
    assert!(size.0 > 0 && size.1 > 0, "the mode is unchanged: {size:?}");
    assert_eq!(valid, Ok(()));
}

#[test]
fn a_render_format_needs_an_output_with_an_allocator() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");

    let (unchanged, without, with) = on_an_output(&display, &backend, &runtime, |output| {
        let commit = |format: FourCc| {
            let mut state = output.state();
            state.set_enabled(true);
            state.set_render_format(format.0);
            state.commit()
        };
        let unchanged = commit(FourCc::XRGB8888);
        let without = commit(FourCc::ARGB8888);
        let with = runtime
            .init_output(output)
            .and_then(|()| commit(FourCc::ARGB8888));
        (unchanged, without, with)
    });
    assert_eq!(unchanged, Ok(()), "the format it has already is no change");
    assert!(matches!(without, Err(Error::Operation(_))));
    assert_eq!(with, Ok(()));
}

#[test]
fn a_scene_is_not_committed_to_an_output_it_cannot_be_drawn_on() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.add_rect(4, 4, [1.0; 4]).expect("something to draw");

    let refused = on_an_output(&display, &backend, &runtime, |output| {
        let enabled = output.enable_with_preferred_mode();
        let scene_output = runtime.add_scene_output(output.id())?;
        let needed = runtime.scene_output_needs_frame(scene_output)?;
        let options = SceneOutputStateOptions::new();
        Some((
            enabled,
            needed,
            runtime.commit_scene_output(scene_output, &options),
            runtime.commit_output(output),
        ))
    });
    let (enabled, needed, by_id, by_output) = refused.expect("a scene output");
    assert_eq!((enabled, needed), (Ok(()), true));
    assert!(matches!(by_id, Err(Error::Operation(_))));
    assert!(matches!(by_output, Err(Error::Operation(_))));
}

#[test]
fn a_scene_is_not_committed_through_a_swapchain_of_another_size() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    let renderer = Renderer::pixman().expect("renderer");
    let allocator = Allocator::autocreate(&backend, &renderer).expect("allocator");
    runtime.add_rect(4, 4, [1.0; 4]).expect("something to draw");

    let commits = on_an_output(&display, &backend, &runtime, |output| {
        runtime.init_output(output).ok()?;
        output.enable_with_preferred_mode().ok()?;
        let scene_output = runtime.scene_output(output.id())?;
        let (width, height) = output.size();
        let commit = |width, height| {
            let swapchain = Swapchain::create(&allocator, width, height, &argb())?;
            let options = SceneOutputStateOptions::new().swapchain(&swapchain);
            runtime.commit_scene_output(scene_output, &options)
        };
        Some([
            commit(width + 1, height),
            commit(width, height + 1),
            commit(width, height),
        ])
    });
    let [wider, taller, same] = commits.expect("an initialised output");
    assert!(matches!(wider, Err(Error::Operation(_))));
    assert!(matches!(taller, Err(Error::Operation(_))));
    assert_eq!(same, Ok(true));
}

#[test]
fn an_output_has_no_place_in_the_layout_before_it_can_show_a_cursor() {
    let _serial = common::headless_guard();
    headless_env();
    let display = Display::new().expect("display");
    let backend = Backend::autocreate(&display.event_loop()).expect("backend");
    let runtime = Runtime::new().expect("runtime");
    runtime.init_graphics(&display, &backend).expect("graphics");
    runtime.create_seat(&display, "seat0").expect("seat");
    runtime.set_cursor_shape(CursorShape::Text);

    let (before, init, after) = on_an_output(&display, &backend, &runtime, |output| {
        let place = || runtime.set_output_position(output.id(), 0, 0);
        let enabled = output.enable_with_preferred_mode();
        (place(), enabled.and(runtime.init_output(output)), place())
    });
    assert_eq!((before, init, after), (None, Ok(()), Some(())));
}
