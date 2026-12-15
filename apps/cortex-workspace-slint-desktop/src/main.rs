//! Native Slint desktop client for Cortex Workspace.
//!
//! The default view is the shell frame (`cortex_workspace_slint_desktop::shell`), connected
//! to the local Workspace service. `--service-socket PATH` names a private service socket,
//! `--data-dir PATH` the client data directory, `--light` the light palette,
//! `--size WIDTHxHEIGHT` the logical window size and `--open ADDRESS` an address to
//! open at start (for example `/m/local/t/TASK`, a task's Conversation). The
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureState {
    Question,
    Result,
    Board,
    Settings,
    PhoneHome,
    PhoneQuestion,
}

impl std::str::FromStr for CaptureState {
    type Err = String;

    fn from_str(state: &str) -> Result<Self, Self::Err> {
        match state {
            "question" => Ok(Self::Question),
            "result" => Ok(Self::Result),
            "board" => Ok(Self::Board),
            "settings" => Ok(Self::Settings),
            "phone-home" => Ok(Self::PhoneHome),
            "phone-question" => Ok(Self::PhoneQuestion),
            _ => Err(format!("unknown service capture state {state}")),
        }
    }
}

#[cfg(target_os = "linux")]
impl CaptureState {
    fn ready(self, shell: &Shell, href: &str) -> bool {
        use slint::Model;
        use workspace_slint_ui::{BoardState, ConvState, KitPane, SettingsState, ShellPage};

        let window = shell.window();
        let phone = matches!(self, Self::PhoneHome | Self::PhoneQuestion);
        if shell.href() != href
            || window.get_touch_layout() != phone
            || (phone && window.get_top_page() != KitPane::Conversation)
        {
            return false;
        }
        match self {
            Self::Question | Self::Result | Self::PhoneQuestion => {
                let conversation = window.get_conversation();
                window.get_page() == ShellPage::Conversation
                    && conversation.state == ConvState::Ready
                    && window.get_conversation_items().row_count() > 0
                    && if self == Self::Result {
                        conversation.result.present && !conversation.result.previous
                    } else {
                        conversation.question.present
                    }
            }
            Self::Board => {
                window.get_page() == ShellPage::Board
                    && window.get_board().state == BoardState::Ready
                    && window.get_board_cards().row_count() > 0
            }
            Self::Settings => {
                window.get_page() == ShellPage::Settings
                    && window.get_settings().state == SettingsState::Ready
            }
            Self::PhoneHome => {
                window.get_page() == ShellPage::Home
                    && window.get_home_projects().row_count() > 0
                    && window.get_home_needs().row_count() > 0
            }
        }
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
    if let Some(href) = &options.open {
        shell.open_href(href);
    }
    let ui = row_model::WindowSession::new();
    {
        // The shell's client index follows every event the bootstrap delivers.
        let shell = shell.clone();
        let log_events = options.log_events;
        let capture = options.service_capture.is_some();
        ui.on_event(move |event| {
            shell.accept(event);
            if capture {
                use workspace_client_core::{bootstrap::Event, client::ClientError};
                match event {
                    Event::RequestFailed(ClientError::InvalidMessage) => {
                        eprintln!("Capture service read rejected an invalid message")
                    }
                    Event::RequestFailed(_) => eprintln!("Capture service read failed"),
                    Event::SubmitFailed(_) => eprintln!("Capture service read was not admitted"),
                    Event::Settings(Err(ClientError::Refused { code, .. })) => {
                        eprintln!("Capture settings read refused: {code}")
                    }
                    Event::Settings(Err(_)) => eprintln!("Capture settings read failed"),
                    Event::StoreRejected => {
                        eprintln!("Capture service update was rejected by the store")
                    }
                    _ => {}
                }
            }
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
                            eprintln!(
                                "EV client board changes received (task rows added: {added})"
                            );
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
            app.try_borrow().is_ok_and(|slot| {
                slot.as_ref()
                    .is_some_and(|client| client.open_project(key.clone()).is_ok())
            })
        });
    }
    {
        // Both normal navigation and service capture use the same Conversation reads.
        let follow = app.clone();
        shell.on_follow_wanted(move |execution| {
            follow.try_borrow().is_ok_and(|slot| {
                slot.as_ref()
                    .is_some_and(|client| client.follow_execution(execution.clone()).is_ok())
            })
        });
        let plan = app.clone();
        shell.on_plan_wanted(move |request, execution, cursor| {
            plan.try_borrow().is_ok_and(|slot| {
                slot.as_ref().is_some_and(|client| {
                    client.read_plan(request, execution.clone(), cursor).is_ok()
                })
            })
        });
        let pull = app.clone();
        shell.on_history_frame(move |subscription| {
            pull.try_borrow().is_ok_and(|slot| {
                slot.as_ref()
                    .is_some_and(|client| client.next_history_frame(subscription).is_ok())
            })
        });
        let reports = app.clone();
        shell.on_report_wanted(move |request, execution, report_id, cursor| {
            reports.try_borrow().is_ok_and(|slot| {
                slot.as_ref().is_some_and(|client| {
                    client
                        .read_report(request, execution, report_id, cursor)
                        .is_ok()
                })
            })
        });
        // The Settings page reads the machine's settings when it is first on view.
        let settings = app.clone();
        shell.on_settings_wanted(move || {
            settings.try_borrow().is_ok_and(|slot| {
                slot.as_ref()
                    .is_some_and(|client| client.read_settings().is_ok())
            })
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
    let capture_timer = slint::Timer::default();
    let capture_result = Rc::new(RefCell::new(None));
    if let Some((state, path)) = &options.service_capture {
        let (state, path) = (*state, path.clone());
        let href = shell.href();
        let shell = shell.clone();
        let capture_result = capture_result.clone();
        let (width, height) = options.size.expect("validated capture size");
        let start = Instant::now();
        let ready_since = std::cell::Cell::new(None::<Instant>);
        let scrolled = std::cell::Cell::new(false);
        capture_timer.start(slint::TimerMode::Repeated, Duration::from_millis(25), move || {
            // Gate on applied shell models, not on connection, a stream ID, or sleep.
            let result = if start.elapsed() >= Duration::from_secs(30) {
                let window = shell.window();
                let conversation = window.get_conversation();
                Err(format!(
                    "{state:?} not ready on {href} after 30 seconds (page: {:?}, settings: {:?}, conversation: {:?}, question: {}, result: {})",
                    window.get_page(),
                    window.get_settings().state,
                    conversation.state,
                    conversation.question.present,
                    conversation.result.present,
                ))
            } else if !state.ready(&shell, &href) {
                ready_since.set(None);
                return;
            } else if state == CaptureState::Settings && !scrolled.get() {
                // The webview reference capture (scripts/webview-ref-capture.mjs) centres
                // the Model pick in a window up to 800 px high; a taller window shows the
                // page where that 800 px capture left it (its scroll is kept per page).
                // The same place here, then the ready wait starts again.
                let window = shell.window();
                let anchor = window.get_settings_capture_anchor();
                if ready_since.get().is_some_and(|since| since.elapsed() >= Duration::from_millis(200)) {
                    window.invoke_restore_page_offset((anchor - height.min(800.) / 2.).max(0.));
                    scrolled.set(true);
                    ready_since.set(None);
                } else if ready_since.get().is_none() {
                    ready_since.set(Some(Instant::now()));
                }
                return;
            } else {
                // The ready view must remain present through its entrance animation.
                let since = ready_since.get().unwrap_or_else(Instant::now);
                ready_since.set(Some(since));
                if since.elapsed() < Duration::from_millis(400) {
                    return;
                }
                shell.window().window().take_snapshot().map_err(|error| error.to_string())
                    .and_then(|image| {
                        if (image.width() as f32, image.height() as f32) != (width, height) {
                            return Err(format!("unexpected snapshot size {}x{}", image.width(), image.height()));
                        }
                        let file = std::fs::File::create_new(&path).map_err(|error| error.to_string())?;
                        let mut encoder = png::Encoder::new(
                            std::io::BufWriter::new(file), image.width(), image.height(),
                        );
                        encoder.set_color(png::ColorType::Rgba);
                        encoder.set_depth(png::BitDepth::Eight);
                        let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
                        writer.write_image_data(image.as_bytes()).map_err(|error| error.to_string())?;
                        writer.finish().map_err(|error| error.to_string())?;
                        println!("NATIVE_SERVICE_READY {state:?} {href}");
                        Ok(())
                    })
            };
            *capture_result.borrow_mut() = Some(result);
            let _ = slint::quit_event_loop();
        });
    }
    let result = run(shell.window().clone_strong(), options, edge, || {});
    capture_timer.stop();
    let stopped = app.borrow_mut().take();
    if stopped.is_some_and(|app| app.shutdown().is_err()) {
        eprintln!("Workspace client worker stopped unexpectedly");
    }
    drop(ui);
    result?;
    if options.service_capture.is_some() {
        capture_result
            .borrow_mut()
            .take()
            .unwrap_or_else(|| Err("window closed before service capture".into()))
            .map_err(slint::PlatformError::Other)?;
    }
    Ok(())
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
        let shell = Shell::new(
            shell_options(&Options::parse([]).unwrap()),
            ShellStorage::memory(),
        );
        assert!(shell.window().get_frameless());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn service_capture_requires_explicit_isolation_and_matching_loaded_view() {
        i_slint_backend_testing::init_no_event_loop();
        let flags = [
            "--service-capture",
            "settings",
            "frame.png",
            "--size",
            "1280x800",
            "--service-socket",
            "private.sock",
            "--data-dir",
            "private-client",
            "--open",
            "/settings/machine/local/orchestration/defaults",
        ];
        assert!(Options::parse(flags[..3].iter().map(ToString::to_string)).is_err());
        let options = Options::parse(flags.map(str::to_string)).unwrap();
        assert_eq!(
            options.service_capture.as_ref().unwrap().0,
            CaptureState::Settings
        );
        let shell = Shell::new(shell_options(&options), ShellStorage::memory());
        let href = options.open.unwrap();
        shell.open_href(&href);
        assert!(!CaptureState::Settings.ready(&shell, &href));
        let mut settings = shell.window().get_settings();
        settings.state = workspace_slint_ui::SettingsState::Ready;
        shell.window().set_settings(settings);
        assert!(CaptureState::Settings.ready(&shell, &href));
        assert!(!CaptureState::Settings.ready(&shell, "/m/local/board"));
        assert!(!CaptureState::Board.ready(&shell, &href));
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
