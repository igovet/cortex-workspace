//! Native Slint desktop client for Cortex Workspace (skeleton and windowing spike).
//!
//! The measurement and spike flags are documented on `spike::Options`: `--renderer`,
//! `--scene`, `--measure`, `--snapshot`, `--log-events`, `--framed`.

#[cfg(target_os = "linux")]
mod app_state;
#[cfg(target_os = "linux")]
mod row_model;
mod spike;

use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::winit_030::WinitWindowAccessor;
use slint::ComponentHandle;
use spike::{Options, Scene, SpikeWindow};

/// Width of the invisible edge-resize border of the frameless Concept E window, in logical
/// pixels. The spike window gets the same width from Slint's own `resize-border-width`.
const EDGE_BORDER: f64 = 6.0;

/// Wires the title band to the window.
///
/// The shared band reports a press on its free part as `drag-requested`; the winit window
/// then asks the windowing system to move it.
fn wire_window_controls(window: &workspace_slint_ui::ConceptEWindow) {
    let weak = window.as_weak();
    window.on_minimize_requested(move || {
        eprintln!("EV minimize_requested");
        if let Some(window) = weak.upgrade() {
            window.window().set_minimized(true);
        }
    });
    let weak = window.as_weak();
    window.on_maximize_requested(move || {
        if let Some(window) = weak.upgrade() {
            let maximized = !window.window().is_maximized();
            window.window().set_maximized(maximized);
            window.set_window_maximized(maximized);
            eprintln!("EV maximize_requested -> {maximized}");
        }
    });
    window.on_close_requested(|| {
        eprintln!("EV close_requested");
        let _ = slint::quit_event_loop();
    });
    let weak = window.as_weak();
    window.on_drag_requested(move || {
        if let Some(window) = weak.upgrade() {
            let started = window
                .window()
                .with_winit_window(|w| w.drag_window().is_ok());
            eprintln!("EV drag_window requested ok={started:?}");
        }
    });
}

fn build_window() -> workspace_slint_ui::ConceptEWindow {
    let window = workspace_slint_ui::new_window();
    wire_window_controls(&window);
    window
}

fn build_spike_window(scene: Scene, framed: bool) -> SpikeWindow {
    let window = SpikeWindow::new().expect("create the spike window");
    window.set_frameless(!framed);
    window.set_rows(if scene == Scene::List { 5000 } else { 40 });
    let weak = window.as_weak();
    window.on_minimize_requested(move || {
        if let Some(window) = weak.upgrade() {
            window.window().set_minimized(true);
        }
    });
    let weak = window.as_weak();
    window.on_maximize_requested(move || {
        if let Some(window) = weak.upgrade() {
            let maximized = !window.window().is_maximized();
            window.window().set_maximized(maximized);
            window.set_window_maximized(maximized);
            eprintln!("EV maximize_requested -> {maximized}");
        }
    });
    window.on_close_requested(|| {
        let _ = slint::quit_event_loop();
    });
    window
}

/// Shows `window`, installs the probe and runs the event loop.
fn run<W: ComponentHandle + 'static>(
    window: W,
    options: &Options,
    edge_border: Option<f64>,
    on_window_start: impl Fn() + 'static,
) -> Result<(), slint::PlatformError> {
    let renderer_label = options.renderer.clone().unwrap_or_else(|| "default".into());
    spike::log_gl_renderer(window.window());
    window.show()?;
    // Slint creates the winit window inside the event loop, not in `show()`, so the filter
    // is installed by a short poll that starts with the loop.
    let installed = spike::install_filter(window.window(), options.log_events, edge_border);
    eprintln!("EV filter installed right after show: {installed}");
    if installed {
        spike::print_window_report(window.window(), &renderer_label);
    } else {
        let weak = window.as_weak();
        let log_events = options.log_events;
        let label = renderer_label.clone();
        let timer = Rc::new(slint::Timer::default());
        let keep = timer.clone();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(1),
            move || {
                if let Some(window) = weak.upgrade() {
                    if spike::install_filter(window.window(), log_events, edge_border) {
                        eprintln!("EV filter installed later");
                        spike::print_window_report(window.window(), &label);
                        keep.stop();
                    }
                }
            },
        );
        Box::leak(Box::new(timer));
    }
    if options.window_ops {
        spike::schedule_window_ops(&window);
    }
    if options.measure_seconds.is_some() || options.snapshot.is_some() {
        spike::start_measurement(
            &window,
            options.measure_seconds,
            options.settle_ms,
            options.snapshot.clone(),
            on_window_start,
        );
    }
    slint::run_event_loop()?;
    window.hide()
}

fn main() -> Result<(), slint::PlatformError> {
    let start = Instant::now();
    let options = match Options::parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("cortex-workspace-slint-desktop: {error}");
            std::process::exit(2);
        }
    };
    spike::select_backend(options.renderer.as_deref())?;
    let renderer = options.renderer.clone().unwrap_or_else(|| "default".into());
    spike::init_probe(
        start,
        &renderer,
        &format!("{:?}", options.scene).to_lowercase(),
    );
    match options.scene {
        Scene::Shell => {
            let window = build_window();
            window.set_frameless(!options.framed);
            let edge = (!options.framed && options.edge_workaround).then_some(EDGE_BORDER);
            #[cfg(target_os = "linux")]
            let ui = row_model::WindowSession::new();
            #[cfg(target_os = "linux")]
            let app = match app_state::start(ui.dispatch()) {
                Ok(app) => Some(app),
                Err(_) => {
                    ui.unavailable();
                    eprintln!("Workspace client state unavailable");
                    None
                }
            };
            #[cfg(all(target_os = "linux", feature = "portal"))]
            workspace_slint_ui::reduced_motion::apply_and_watch(&window);
            let result = run(window, &options, edge, || {});
            #[cfg(target_os = "linux")]
            if app.is_some_and(|app| app.shutdown().is_err()) {
                eprintln!("Workspace client worker stopped unexpectedly");
            }
            result
        }
        scene => {
            let window = build_spike_window(scene, options.framed);
            window.set_info(format!("Slint window spike - {renderer} - {scene:?}").into());
            let weak = window.as_weak();
            let animate = scene == Scene::List;
            run(window, &options, None, move || {
                if let (true, Some(window)) = (animate, weak.upgrade()) {
                    window.set_run(true);
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_controls_are_wired_without_a_display() {
        i_slint_backend_testing::init_no_event_loop();
        let window = build_window();
        assert!(window.get_frameless());
        window.invoke_maximize_requested();
        assert!(window.get_window_maximized());
        window.invoke_maximize_requested();
        assert!(!window.get_window_maximized());
    }

    #[test]
    fn spike_window_builds_with_the_requested_scene_size() {
        i_slint_backend_testing::init_no_event_loop();
        let window = build_spike_window(Scene::List, false);
        assert_eq!(window.get_rows(), 5000);
        assert!(window.get_frameless());
        let window = build_spike_window(Scene::Band, true);
        assert_eq!(window.get_rows(), 40);
        assert!(!window.get_frameless());
    }
}
