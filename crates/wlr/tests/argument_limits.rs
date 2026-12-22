//! Arguments wlroots asserts on are refused before they reach it. An assertion
//! aborts the process, so these tests surviving is most of what they show.

mod common;

use wlr::{Backend, Band, Display, Error, Runtime, SceneOutputId, Until};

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
