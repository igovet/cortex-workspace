//! Native Slint desktop client for Cortex Workspace.
//!
//! The default view is the shell frame (`cortex_workspace_slint_desktop::shell`), connected
//! to the local Workspace service. `--service-socket PATH` names a private service socket,
//! `--data-dir PATH` the client data directory, `--light` the light palette and
//! `--size WIDTHxHEIGHT` the logical window size. The
//! measurement and windowing spike flags are documented on `spike::Options`:
//! `--renderer`, `--scene`, `--measure`, `--snapshot`, `--snapshot-at-ms`, `--log-events`,
//! `--framed`, `--no-edge-workaround`, `--window-ops`.

mod spike;

use std::rc::Rc;
use std::time::{Duration, Instant};

use cortex_workspace_slint_desktop::shell::{Shell, ShellOptions, ShellStorage};
use slint::ComponentHandle;
use spike::{Options, Scene, SpikeWindow};

/// Width of the invisible edge-resize border of the frameless shell window, in logical
/// pixels. The spike window gets the same width from Slint's own `resize-border-width`.
const EDGE_BORDER: f64 = 6.0;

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
            options
                .snapshot
                .clone()
                .map(|path| (path, options.snapshot_at_ms)),
            on_window_start,
        );
    }
    slint::run_event_loop()?;
    window.hide()
}

fn shell_options(options: &Options) -> ShellOptions {
    ShellOptions {
        frameless: !options.framed,
        dark: !options.light,
        size: options.size,
        ..ShellOptions::default()
    }
}

/// The shell against the local service: the bootstrap reads on its own thread and its
/// events reach the window through the UI-thread row models.
#[cfg(target_os = "linux")]
fn run_shell(options: &Options) -> Result<(), slint::PlatformError> {
    use cortex_workspace_slint_desktop::{app_state, row_model};
    use std::{cell::RefCell, sync::Arc};

    let endpoint = app_state::Endpoint {
        socket: options.service_socket.clone(),
        data_dir: options.data_dir.clone(),
    };
    let storage = endpoint
        .data_dir()
        .and_then(|dir| ShellStorage::files(&dir))
        .unwrap_or_else(|_| {
            eprintln!("Workspace client storage unavailable; nothing is remembered this session");
            ShellStorage::memory()
        });
    let shell = Shell::new(shell_options(options), storage);
    let ui = row_model::WindowSession::new();
    {
        // The shell's client index follows every event the bootstrap delivers.
        let shell = shell.clone();
        let log_events = options.log_events;
        ui.on_event(move |event| {
            shell.accept(event);
            if log_events {
                use workspace_client_core::{
                    bootstrap::{Event, StartupState},
                    diff::RowOp,
                    model::{ConnectionInfo, ConnectionState},
                };
                match event {
                    Event::Projects(_) => eprintln!("EV client project changes received"),
                    Event::State(StartupState::Connection(ConnectionInfo {
                        state: ConnectionState::Connected,
                        ..
                    })) => eprintln!("EV client connected"),
                    Event::State(_) => eprintln!("EV client state changed"),
                    Event::Store(changes) => {
                        if let Some(board) = &changes.board {
                            let added = board
                                .tasks
                                .operations()
                                .iter()
                                .filter(|op| matches!(op, RowOp::Insert { .. }))
                                .count();
                            eprintln!("EV client board changes received (task rows added: {added})");
                        }
                    }
                    Event::RequestFailed(_) => eprintln!("EV client request failed"),
                    Event::SubmitFailed(_) => eprintln!("EV client request submission failed"),
                    Event::StoreRejected => eprintln!("EV client store update rejected"),
                    _ => {}
                }
            }
        });
    }
    let dispatch = Arc::new(ui.dispatch());
    let start = {
        let endpoint = endpoint.clone();
        move || {
            let dispatch = dispatch.clone();
            app_state::start_at(&endpoint, move |event| dispatch(event))
        }
    };
    let app = Rc::new(RefCell::new(match start() {
        Ok(app) => Some(app),
        Err(_) => {
            ui.unavailable();
            eprintln!("Workspace client state unavailable");
            None
        }
    }));
    {
        // The sidebar's project tree needs every board; the shell asks for each once per
        // connection and asks again when the command queue was full.
        let app = app.clone();
        shell.on_board_wanted(move |key| {
            app.try_borrow()
                .is_ok_and(|slot| slot.as_ref().is_some_and(|client| client.open_project(key.clone()).is_ok()))
        });
    }
    {
        let app = app.clone();
        let restarted = shell.clone();
        shell.on_retry(move || {
            {
                let mut slot = app.borrow_mut();
                if slot.as_ref().is_some_and(|client| client.refresh().is_ok()) {
                    return;
                }
                // The client stopped (or never started): start a new one.
                if let Some(stopped) = slot.take() {
                    let _ = stopped.shutdown();
                }
            }
            // The new client's rows start afresh.
            restarted.reset_client();
            let started = start().ok();
            *app.borrow_mut() = started;
        });
    }
    #[cfg(feature = "portal")]
    workspace_slint_ui::reduced_motion::apply_and_watch(shell.window());
    let edge = (!options.framed && options.edge_workaround).then_some(EDGE_BORDER);
    let result = run(shell.window().clone_strong(), options, edge, || {});
    let stopped = app.borrow_mut().take();
    if stopped.is_some_and(|app| app.shutdown().is_err()) {
        eprintln!("Workspace client worker stopped unexpectedly");
    }
    drop(ui);
    result
}

#[cfg(not(target_os = "linux"))]
fn run_shell(options: &Options) -> Result<(), slint::PlatformError> {
    let shell = Shell::new(shell_options(options), ShellStorage::memory());
    let edge = (!options.framed && options.edge_workaround).then_some(EDGE_BORDER);
    run(shell.window().clone_strong(), options, edge, || {})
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
        Scene::Shell => run_shell(&options),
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
    fn the_default_view_is_the_shell_with_the_requested_frame_and_theme() {
        i_slint_backend_testing::init_no_event_loop();
        let options = Options::parse(["--framed".to_string(), "--light".to_string()]).unwrap();
        assert_eq!(options.scene, Scene::Shell);
        let shell = Shell::new(shell_options(&options), ShellStorage::memory());
        assert!(!shell.window().get_frameless());
        let shell = Shell::new(shell_options(&Options::parse([]).unwrap()), ShellStorage::memory());
        assert!(shell.window().get_frameless());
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
