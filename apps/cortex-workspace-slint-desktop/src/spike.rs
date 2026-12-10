//! Windowing and measurement spike for the native Slint desktop client.
//!
//! The module holds three things the later parity and measurement work reuses:
//!
//! * command-line [`Options`] that select the renderer and a scene,
//! * a probe (`install_filter`, [`start_measurement`]) that reports the winit backend in use,
//!   the time to the first frame, the redraw interval and the process cost of a scene,
//! * a self-contained PNG writer so a snapshot of the window can be saved without extra
//!   crates.
//!
//! Everything prints one-line `SPIKE_*` records on stdout, so a harness can grep them.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::window::{CursorIcon, ResizeDirection};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::ComponentHandle;

slint::slint! {
    #[edition = "1.19"]
    import { ListView } from "std-widgets.slint";

    component BandButton inherits Rectangle {
        in property <string> glyph;
        in property <string> label;
        in property <bool> danger: false;
        callback activated();
        width: 40px;
        background: touch.has-hover ? (root.danger ? #c0392b : #2b2f37) : transparent;
        accessible-role: button;
        accessible-label: root.label;
        accessible-action-default => {
            root.activated();
        }
        Text {
            text: root.glyph;
            color: #e8eaed;
            horizontal-alignment: center;
            vertical-alignment: center;
            accessible-role: none;
        }
        touch := TouchArea {
            clicked => {
                root.activated();
            }
        }
    }

    // A frameless window with the recommended title band: WindowMoveArea moves the window
    // after a drag threshold, a TouchArea inside it keeps the double click, the built-in
    // `resize-border-width` resizes from the edges, and the buttons are real controls.
    export component SpikeWindow inherits Window {
        in property <string> info;
        in property <int> rows: 40;
        in property <bool> run: false;
        in property <bool> window-maximized: false;
        in property <bool> frameless: true;
        in-out property <length> list-y: -phase * (root.rows * 24px - 500px);
        property <float> phase: root.run ? 1.0 : 0.0;
        animate phase {
            duration: 12s;
            iteration-count: -1;
            easing: linear;
        }
        callback minimize-requested();
        callback maximize-requested();
        callback close-requested();

        title: "Cortex Slint window spike";
        no-frame: root.frameless;
        resize-border-width: 6px;
        background: #14161a;
        min-width: 480px;
        min-height: 360px;
        preferred-width: 1000px;
        preferred-height: 700px;

        VerticalLayout {
            Rectangle {
                height: 40px;
                background: #1b1e24;
                WindowMoveArea {
                    TouchArea {
                        double-clicked => {
                            root.maximize-requested();
                        }
                    }
                    HorizontalLayout {
                        padding-left: 12px;
                        spacing: 8px;
                        Text {
                            text: root.info;
                            color: #e8eaed;
                            vertical-alignment: center;
                            font-weight: 600;
                            overflow: elide;
                        }
                        Rectangle { }
                        BandButton {
                            label: "Minimize";
                            glyph: "–";
                            activated => {
                                root.minimize-requested();
                            }
                        }
                        BandButton {
                            label: root.window-maximized ? "Restore" : "Maximize";
                            glyph: root.window-maximized ? "❐" : "□";
                            activated => {
                                root.maximize-requested();
                            }
                        }
                        BandButton {
                            label: "Close";
                            glyph: "✕";
                            danger: true;
                            activated => {
                                root.close-requested();
                            }
                        }
                    }
                }
            }
            ListView {
                content-y <=> root.list-y;
                for i in root.rows: Rectangle {
                    height: 24px;
                    background: mod(i, 2) == 0 ? #181b20 : transparent;
                    Text {
                        x: 12px;
                        text: "Row " + i + "  Lorem ipsum dolor sit amet, consectetur adipiscing elit";
                        color: #e8eaed;
                        font-size: 13px;
                        vertical-alignment: center;
                    }
                }
            }
        }
    }
}

/// The scene a run opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scene {
    /// The desktop shell frame, the app's default view.
    Shell,
    /// The spike window with the recommended title band and a short list.
    Band,
    /// The spike window with 5000 rows scrolled continuously by a Slint animation.
    List,
    /// The spike window, static: for idle CPU and memory.
    Idle,
}

/// Command-line options of the desktop binary (spike surface).
#[derive(Debug)]
pub struct Options {
    /// `femtovg`, `software` or `skia`; the Slint default when `None`.
    pub renderer: Option<String>,
    pub scene: Scene,
    /// Measure and quit after this many seconds (after a settle period).
    pub measure_seconds: Option<f64>,
    /// Settle period before the measured window starts.
    pub settle_ms: u64,
    /// Save a PNG snapshot of the window here once it has been drawn.
    pub snapshot: Option<PathBuf>,
    /// When the snapshot is taken, in milliseconds after the first frame (400 by default).
    pub snapshot_at_ms: u64,
    /// Print winit events that matter for window management on stderr.
    pub log_events: bool,
    /// Resize the frameless shell window from its edges through a winit event filter.
    pub edge_workaround: bool,
    /// Keep the native frame (decorations) instead of the frameless title band.
    pub framed: bool,
    /// Without input devices: maximize, restore, minimize through the window API on a
    /// schedule and log the compositor's answer, then quit.
    pub window_ops: bool,
    /// The shell's Workspace service socket (`--service-socket PATH`); the compiled
    /// channel's socket when absent.
    pub service_socket: Option<PathBuf>,
    /// The shell's client data directory (`--data-dir PATH`); the channel's user data
    /// directory when absent.
    pub data_dir: Option<PathBuf>,
    /// The light palette (`--light`); the shell starts dark otherwise.
    pub light: bool,
    /// The shell's logical window size (`--size 1280x800`); its preferred size otherwise.
    pub size: Option<(f32, f32)>,
    /// An address the shell opens at start (`--open /m/local/t/TASK`), as a link does.
    pub open: Option<String>,
    /// Capture one rendered service-backed shell page, then exit (Linux dev loop).
    pub service_capture: Option<(crate::CaptureState, PathBuf)>,
}

impl Options {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut options = Options {
            renderer: None,
            scene: Scene::Shell,
            measure_seconds: None,
            settle_ms: 1000,
            snapshot: None,
            snapshot_at_ms: 400,
            log_events: false,
            edge_workaround: true,
            framed: false,
            window_ops: false,
            service_socket: None,
            data_dir: None,
            light: false,
            size: None,
            open: None,
            service_capture: None,
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
            match arg.as_str() {
                "--renderer" => options.renderer = Some(value("--renderer")?),
                "--scene" => {
                    options.scene = match value("--scene")?.as_str() {
                        "shell" => Scene::Shell,
                        "band" => Scene::Band,
                        "list" => Scene::List,
                        "idle" => Scene::Idle,
                        other => return Err(format!("unknown scene {other}")),
                    }
                }
                "--measure" => {
                    let seconds = value("--measure")?;
                    options.measure_seconds = Some(
                        seconds
                            .parse()
                            .map_err(|_| format!("bad seconds {seconds}"))?,
                    );
                }
                "--settle-ms" => {
                    let ms = value("--settle-ms")?;
                    options.settle_ms = ms.parse().map_err(|_| format!("bad ms {ms}"))?;
                }
                "--snapshot" => options.snapshot = Some(PathBuf::from(value("--snapshot")?)),
                "--log-events" => options.log_events = true,
                "--no-edge-workaround" => options.edge_workaround = false,
                "--framed" => options.framed = true,
                "--window-ops" => options.window_ops = true,
                "--service-socket" => {
                    options.service_socket = Some(PathBuf::from(value("--service-socket")?));
                }
                "--data-dir" => options.data_dir = Some(PathBuf::from(value("--data-dir")?)),
                "--service-capture" => {
                    let state = value("--service-capture STATE PNG")?.parse()?;
                    let path = PathBuf::from(value("--service-capture STATE PNG")?);
                    options.service_capture = Some((state, path));
                }
                "--light" => options.light = true,
                "--open" => options.open = Some(value("--open")?),
                "--size" => {
                    let size = value("--size")?;
                    let parsed = size
                        .split_once('x')
                        .and_then(|(w, h)| Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?)))
                        .filter(|(w, h)| *w > 0.0 && *h > 0.0);
                    options.size = Some(parsed.ok_or_else(|| format!("bad size {size}"))?);
                }
                "--snapshot-at-ms" => {
                    let ms = value("--snapshot-at-ms")?;
                    options.snapshot_at_ms = ms.parse().map_err(|_| format!("bad ms {ms}"))?;
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        if options.service_capture.is_some()
            && (!cfg!(target_os = "linux")
                || options.scene != Scene::Shell
                || options.open.is_none()
                || options.size.is_none()
                || options.service_socket.is_none()
                || options.data_dir.is_none()
                || options.snapshot.is_some()
                || options.measure_seconds.is_some()
                || options.window_ops)
        {
            return Err("--service-capture requires a Linux shell with explicit route, size, socket and data directory, without spike options".into());
        }
        Ok(options)
    }
}

/// Calls the window API for maximize, restore and minimize on a schedule and logs the
/// answer 400 ms after each call (`is_maximized`, `is_minimized`, plus the winit events the
/// compositor sends), then quits. This exercises the protocol requests without a pointer.
pub fn schedule_window_ops<W: ComponentHandle + 'static>(component: &W) {
    for (at_ms, op) in [
        (1500u64, "maximize"),
        (3000, "restore"),
        (4500, "minimize"),
        (6500, "quit"),
    ] {
        let weak = component.as_weak();
        slint::Timer::single_shot(Duration::from_millis(at_ms), move || {
            let Some(component) = weak.upgrade() else {
                return;
            };
            let window = component.window();
            match op {
                "maximize" => window.set_maximized(true),
                "restore" => window.set_maximized(false),
                "minimize" => window.set_minimized(true),
                _ => {
                    let _ = slint::quit_event_loop();
                    return;
                }
            }
            eprintln!("EV op {op} requested");
            let weak = component.as_weak();
            slint::Timer::single_shot(Duration::from_millis(400), move || {
                if let Some(component) = weak.upgrade() {
                    let window = component.window();
                    eprintln!(
                        "EV op {op} answer: maximized={} minimized={} size={}x{}",
                        window.is_maximized(),
                        window.is_minimized(),
                        window.size().width,
                        window.size().height
                    );
                }
            });
        });
    }
}

/// Selects the winit backend and, when asked, a renderer. Must run before any window exists.
pub fn select_backend(renderer: Option<&str>) -> Result<(), slint::PlatformError> {
    let mut selector = slint::BackendSelector::new().backend_name("winit".into());
    if let Some(renderer) = renderer {
        selector = selector.renderer_name(renderer.into());
    }
    selector.select()
}

// ---------------------------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------------------------

struct Probe {
    start: Instant,
    renderer: String,
    scene: String,
    backend: Cell<&'static str>,
    redraws: RefCell<Vec<Instant>>,
    first_redraw: Cell<Option<Instant>>,
    first_done: Cell<Option<Instant>>,
    window_begin: Cell<Option<(Instant, u64)>>,
}

thread_local! {
    static PROBE: RefCell<Option<Rc<Probe>>> = const { RefCell::new(None) };
}

fn probe() -> Option<Rc<Probe>> {
    PROBE.with(|p| p.borrow().clone())
}

/// Creates the probe. `start` is the instant the process began `main`.
pub fn init_probe(start: Instant, renderer: &str, scene: &str) {
    let probe = Rc::new(Probe {
        start,
        renderer: renderer.to_string(),
        scene: scene.to_string(),
        backend: Cell::new("unknown"),
        redraws: RefCell::new(Vec::new()),
        first_redraw: Cell::new(None),
        first_done: Cell::new(None),
        window_begin: Cell::new(None),
    });
    PROBE.with(|p| *p.borrow_mut() = Some(probe));
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Names the windowing system of a live winit window.
pub fn backend_name(window: &slint::Window) -> &'static str {
    window
        .with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Wayland(_)) => "wayland",
            Ok(RawWindowHandle::Xlib(_)) | Ok(RawWindowHandle::Xcb(_)) => "x11",
            Ok(_) => "other",
            Err(_) => "no-handle",
        })
        .unwrap_or("no-winit-window")
}

/// Installs the window event filter: probe hooks, optional event log and the optional
/// edge-resize workaround for frameless windows that have no `resize-border-width`.
///
/// The winit window only exists once the Slint window is shown, so call this after `show()`.
pub fn install_filter(window: &slint::Window, log_events: bool, edge_border: Option<f64>) -> bool {
    if !window.has_winit_window() {
        return false;
    }
    if let Some(probe) = probe() {
        probe.backend.set(backend_name(window));
    }
    let direction: Rc<Cell<Option<ResizeDirection>>> = Rc::new(Cell::new(None));
    let started = probe().map(|p| p.start).unwrap_or_else(Instant::now);
    window.on_winit_window_event(move |slint_window, event| {
        match event {
            WindowEvent::RedrawRequested => {
                if let Some(probe) = probe() {
                    let now = Instant::now();
                    probe.redraws.borrow_mut().push(now);
                    if probe.first_redraw.get().is_none() {
                        probe.first_redraw.set(Some(now));
                        // Runs after the whole first redraw (draw and present) returned.
                        let _ = slint::invoke_from_event_loop(first_frame_done);
                    }
                }
            }
            WindowEvent::Moved(position) if log_events => {
                eprintln!(
                    "EV {:.0}ms Moved {},{}",
                    ms(started.elapsed()),
                    position.x,
                    position.y
                );
            }
            WindowEvent::Resized(size) if log_events => {
                eprintln!(
                    "EV {:.0}ms Resized {}x{}",
                    ms(started.elapsed()),
                    size.width,
                    size.height
                );
            }
            WindowEvent::Occluded(occluded) if log_events => {
                eprintln!("EV {:.0}ms Occluded {occluded}", ms(started.elapsed()));
            }
            WindowEvent::Focused(focused) if log_events => {
                eprintln!("EV {:.0}ms Focused {focused}", ms(started.elapsed()));
            }
            WindowEvent::CursorMoved { position, .. } => {
                if log_events {
                    // Window-relative pointer position: on Wayland, where a client cannot read
                    // its own position, it tells where the window is relative to a known pointer.
                    eprintln!(
                        "EV {:.0}ms cursor {:.0},{:.0}",
                        ms(started.elapsed()),
                        position.x,
                        position.y
                    );
                }
                if let Some(border) = edge_border {
                    if !slint_window.is_maximized() && !slint_window.is_fullscreen() {
                        let size = slint_window.size();
                        let scale = f64::from(slint_window.scale_factor());
                        let hit = resize_direction(
                            f64::from(size.width),
                            f64::from(size.height),
                            position.x,
                            position.y,
                            border * scale,
                        );
                        if hit != direction.get() {
                            direction.set(hit);
                            slint_window.with_winit_window(|w| w.set_cursor(resize_cursor(hit)));
                        }
                    } else {
                        direction.set(None);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if log_events {
                    eprintln!(
                        "EV {:.0}ms MouseInput {state:?} {button:?}",
                        ms(started.elapsed())
                    );
                }
                if (*state, *button) != (ElementState::Pressed, MouseButton::Left)
                    || edge_border.is_none()
                {
                    return EventResult::Propagate;
                }
                if let Some(hit) = direction.get() {
                    let started_resize = slint_window
                        .with_winit_window(|w| w.drag_resize_window(hit).is_ok())
                        .unwrap_or(false);
                    if log_events {
                        eprintln!("EV drag_resize_window {hit:?} ok={started_resize}");
                    }
                    if started_resize {
                        return EventResult::PreventDefault;
                    }
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });
    true
}

fn first_frame_done() {
    let Some(probe) = probe() else { return };
    if probe.first_done.get().is_some() {
        return;
    }
    probe.first_done.set(Some(Instant::now()));
}

/// Hit-tests a point against the window border, like Slint's built-in resize border.
pub fn resize_direction(
    width: f64,
    height: f64,
    x: f64,
    y: f64,
    border: f64,
) -> Option<ResizeDirection> {
    let west = x < border;
    let east = x > width - border;
    let north = y < border;
    let south = y > height - border;
    match (west, east, north, south) {
        (true, _, true, _) => Some(ResizeDirection::NorthWest),
        (true, _, _, true) => Some(ResizeDirection::SouthWest),
        (_, true, true, _) => Some(ResizeDirection::NorthEast),
        (_, true, _, true) => Some(ResizeDirection::SouthEast),
        (true, ..) => Some(ResizeDirection::West),
        (_, true, ..) => Some(ResizeDirection::East),
        (_, _, true, _) => Some(ResizeDirection::North),
        (_, _, _, true) => Some(ResizeDirection::South),
        _ => None,
    }
}

fn resize_cursor(direction: Option<ResizeDirection>) -> CursorIcon {
    match direction {
        Some(ResizeDirection::East) => CursorIcon::EResize,
        Some(ResizeDirection::West) => CursorIcon::WResize,
        Some(ResizeDirection::North) => CursorIcon::NResize,
        Some(ResizeDirection::South) => CursorIcon::SResize,
        Some(ResizeDirection::NorthEast) => CursorIcon::NeResize,
        Some(ResizeDirection::NorthWest) => CursorIcon::NwResize,
        Some(ResizeDirection::SouthEast) => CursorIcon::SeResize,
        Some(ResizeDirection::SouthWest) => CursorIcon::SwResize,
        None => CursorIcon::Default,
    }
}

/// Starts the timers that drive a measurement: wait for the first frame, settle, run the
/// scene for `seconds`, print the result and quit. `on_window_start` runs when the measured
/// window starts (the list scene starts scrolling there).
pub fn start_measurement<W: ComponentHandle + 'static>(
    component: &W,
    seconds: Option<f64>,
    settle_ms: u64,
    snapshot: Option<(PathBuf, u64)>,
    on_window_start: impl Fn() + 'static,
) {
    let window_weak = component.as_weak();
    // Poll for the first completed frame; cheaper than threading a signal through.
    let timer = Box::leak(Box::new(slint::Timer::default()));
    let started = Cell::new(false);
    let snapshot_done = Cell::new(false);
    let finished = Cell::new(false);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(2),
        move || {
            let Some(probe) = probe() else { return };
            let Some(done) = probe.first_done.get() else {
                return;
            };
            let since_done = done.elapsed();
            if let Some((path, at_ms)) = snapshot.as_ref() {
                if !snapshot_done.get() && since_done >= Duration::from_millis(*at_ms) {
                    snapshot_done.set(true);
                    match window_weak.upgrade().map(|w| w.window().take_snapshot()) {
                        Some(Ok(buffer)) => {
                            let png =
                                encode_png(buffer.width(), buffer.height(), buffer.as_bytes());
                            match std::fs::write(path, png) {
                                Ok(()) => println!(
                                    "SPIKE_SNAPSHOT path={} size={}x{}",
                                    path.display(),
                                    buffer.width(),
                                    buffer.height()
                                ),
                                Err(error) => println!("SPIKE_SNAPSHOT_ERROR write {error}"),
                            }
                        }
                        Some(Err(error)) => println!("SPIKE_SNAPSHOT_ERROR {error}"),
                        None => println!("SPIKE_SNAPSHOT_ERROR window gone"),
                    }
                    if seconds.is_none() {
                        let _ = slint::quit_event_loop();
                    }
                }
            }
            let Some(seconds) = seconds else { return };
            if !started.get() && since_done >= Duration::from_millis(settle_ms) {
                started.set(true);
                probe.redraws.borrow_mut().clear();
                probe.window_begin.set(Some((Instant::now(), cpu_ticks())));
                on_window_start();
            }
            if let Some((begin, ticks_begin)) = probe.window_begin.get() {
                if begin.elapsed().as_secs_f64() >= seconds && !finished.replace(true) {
                    print_result(&probe, begin, ticks_begin);
                    let _ = slint::quit_event_loop();
                }
            }
        },
    );
}

fn print_result(probe: &Probe, begin: Instant, ticks_begin: u64) {
    let wall = begin.elapsed().as_secs_f64();
    let cpu_seconds = (cpu_ticks().saturating_sub(ticks_begin)) as f64 / CLOCK_TICKS_PER_SECOND;
    let mut intervals: Vec<f64> = probe
        .redraws
        .borrow()
        .windows(2)
        .map(|pair| ms(pair[1].duration_since(pair[0])))
        .collect();
    intervals.sort_by(f64::total_cmp);
    let percentile = |p: f64| -> f64 {
        if intervals.is_empty() {
            return f64::NAN;
        }
        let index = ((intervals.len() - 1) as f64 * p).round() as usize;
        intervals[index]
    };
    let first_ms = probe
        .first_done
        .get()
        .map(|done| ms(done.duration_since(probe.start)))
        .unwrap_or(f64::NAN);
    let first_redraw_ms = probe
        .first_redraw
        .get()
        .map(|at| ms(at.duration_since(probe.start)))
        .unwrap_or(f64::NAN);
    println!(
        "SPIKE_RESULT scene={} renderer={} backend={} first_redraw_ms={:.1} first_frame_ms={:.1} \
         since_exec_to_first_frame_ms={:.0} window_s={:.2} redraws={} redraw_hz={:.1} \
         interval_p50_ms={:.2} interval_p95_ms={:.2} interval_max_ms={:.2} cpu_s={:.3} \
         cpu_pct={:.2} rss_kb={} pss_kb={}",
        probe.scene,
        probe.renderer,
        probe.backend.get(),
        first_redraw_ms,
        first_ms,
        since_exec_ms() - ms(probe.start.elapsed()) + first_ms,
        wall,
        intervals.len() + usize::from(!intervals.is_empty()),
        intervals.len() as f64 / wall,
        percentile(0.5),
        percentile(0.95),
        percentile(1.0),
        cpu_seconds,
        100.0 * cpu_seconds / wall,
        proc_kb("/proc/self/status", "VmRSS:"),
        proc_kb("/proc/self/smaps_rollup", "Pss:"),
    );
}

/// Clock ticks per second as `getconf CLK_TCK` reports it on Linux.
const CLOCK_TICKS_PER_SECOND: f64 = 100.0;

/// User plus system CPU ticks of this process.
pub fn cpu_ticks() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // Fields after the command name, which may contain spaces: state is index 0.
    let Some(rest) = stat.rfind(')').map(|i| &stat[i + 2..]) else {
        return 0;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |index: usize| {
        fields
            .get(index)
            .and_then(|f| f.parse::<u64>().ok())
            .unwrap_or(0)
    };
    field(11) + field(12)
}

/// Milliseconds since this process was started, from `/proc` (10 ms resolution).
pub fn since_exec_ms() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let Some(rest) = stat.rfind(')').map(|i| &stat[i + 2..]) else {
        return f64::NAN;
    };
    let started: f64 = rest
        .split_whitespace()
        .nth(19)
        .and_then(|f| f.parse().ok())
        .unwrap_or(f64::NAN);
    let uptime: f64 = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|f| f.parse().ok()))
        .unwrap_or(f64::NAN);
    (uptime - started / CLOCK_TICKS_PER_SECOND) * 1000.0
}

fn proc_kb(path: &str, key: &str) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with(key))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse().ok())
        })
        .unwrap_or(0)
}

/// Prints the OpenGL renderer string a GL renderer ends up with (Mesa llvmpipe is a CPU
/// rasteriser, so it matters for every number measured on a host without a GPU). Prints the
/// refusal for the software renderer, which has no rendering notifier.
pub fn log_gl_renderer(window: &slint::Window) {
    const GL_RENDERER: u32 = 0x1F01;
    const GL_VERSION: u32 = 0x1F02;
    let result = window.set_rendering_notifier(|state, api| {
        let (
            slint::RenderingState::RenderingSetup,
            slint::GraphicsAPI::NativeOpenGL { get_proc_address },
        ) = (state, api)
        else {
            return;
        };
        let pointer = get_proc_address(c"glGetString");
        if pointer.is_null() {
            println!("SPIKE_GL glGetString unavailable");
            return;
        }
        // SAFETY: `glGetString` has this C signature in every OpenGL version.
        let get_string: extern "system" fn(u32) -> *const std::ffi::c_char =
            unsafe { std::mem::transmute(pointer) };
        let text = |name: u32| {
            let raw = get_string(name);
            if raw.is_null() {
                "?".to_string()
            } else {
                // SAFETY: a non-null result of glGetString is a NUL-terminated string.
                unsafe { std::ffi::CStr::from_ptr(raw) }
                    .to_string_lossy()
                    .into_owned()
            }
        };
        println!(
            "SPIKE_GL renderer=\"{}\" version=\"{}\"",
            text(GL_RENDERER),
            text(GL_VERSION)
        );
    });
    if let Err(error) = result {
        println!("SPIKE_GL no-rendering-notifier: {error:?}");
    }
}

/// Prints the facts about the live window that the capability table needs.
pub fn print_window_report(window: &slint::Window, renderer: &str) {
    let size = window.size();
    let position = window.position();
    let decorated = window.with_winit_window(|w| w.is_decorated());
    let resizable = window.with_winit_window(|w| w.is_resizable());
    println!(
        "SPIKE_WINDOW backend={} renderer={} size={}x{} pos={},{} scale={} decorated={:?} resizable={:?} \
         WAYLAND_DISPLAY={} DISPLAY={}",
        backend_name(window),
        renderer,
        size.width,
        size.height,
        position.x,
        position.y,
        window.scale_factor(),
        decorated,
        resizable,
        std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "-".into()),
        std::env::var("DISPLAY").unwrap_or_else(|_| "-".into()),
    );
}

// ---------------------------------------------------------------------------------------------
// PNG
// ---------------------------------------------------------------------------------------------

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut body = kind.to_vec();
    body.extend_from_slice(data);
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32(&body).to_be_bytes());
}

/// Encodes RGBA8 pixels as a PNG with stored (uncompressed) deflate blocks. Large but valid,
/// and it needs no crate, so the spike adds no dependency.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    assert_eq!(
        rgba.len(),
        width as usize * height as usize * 4,
        "RGBA8 buffer size"
    );
    let row = width as usize * 4;
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for line in rgba.chunks(row) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    let mut zlib = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65535).peekable();
    while let Some(block) = blocks.next() {
        zlib.push(u8::from(blocks.peek().is_none()));
        zlib.extend_from_slice(&(block.len() as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    png
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_and_adler32_match_the_reference_values() {
        // Reference values for the ASCII string "123456789".
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn png_has_signature_header_and_end_chunk() {
        let png = encode_png(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]);
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 1]);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn png_splits_large_images_into_stored_blocks() {
        let png = encode_png(300, 100, &vec![7u8; 300 * 100 * 4]);
        // 120 100 bytes of raw data need two stored blocks.
        assert!(png.len() > 120_000);
    }

    #[test]
    fn edge_hit_test_matches_the_border_rules() {
        assert_eq!(
            resize_direction(100.0, 100.0, 1.0, 1.0, 6.0),
            Some(ResizeDirection::NorthWest)
        );
        assert_eq!(
            resize_direction(100.0, 100.0, 99.0, 50.0, 6.0),
            Some(ResizeDirection::East)
        );
        assert_eq!(
            resize_direction(100.0, 100.0, 50.0, 99.0, 6.0),
            Some(ResizeDirection::South)
        );
        assert_eq!(resize_direction(100.0, 100.0, 50.0, 50.0, 6.0), None);
    }

    #[test]
    fn options_parse_the_measurement_flags() {
        let args = [
            "--renderer",
            "software",
            "--scene",
            "list",
            "--measure",
            "5",
        ]
        .map(String::from);
        let options = Options::parse(args).expect("valid options");
        assert_eq!(options.renderer.as_deref(), Some("software"));
        assert_eq!(options.scene, Scene::List);
        assert_eq!(options.measure_seconds, Some(5.0));
        assert!(Options::parse(["--scene".to_string(), "nope".to_string()]).is_err());
    }

    #[test]
    fn options_parse_the_shell_endpoint_and_theme() {
        let options = Options::parse(
            [
                "--service-socket",
                "/run/x/service.sock",
                "--data-dir",
                "/d",
                "--light",
            ]
            .map(String::from),
        )
        .expect("valid options");
        assert_eq!(options.scene, Scene::Shell);
        assert_eq!(
            options.service_socket,
            Some(PathBuf::from("/run/x/service.sock"))
        );
        assert_eq!(options.data_dir, Some(PathBuf::from("/d")));
        assert!(options.light);
        assert!(Options::parse(["--service-socket".to_string()]).is_err());
        let options =
            Options::parse(["--size", "390x844", "--snapshot-at-ms", "2000"].map(String::from))
                .expect("valid options");
        assert_eq!(options.size, Some((390.0, 844.0)));
        assert_eq!(options.snapshot_at_ms, 2000);
        assert!(Options::parse(["--size", "wide"].map(String::from)).is_err());
        assert!(Options::parse(["--size", "0x10"].map(String::from)).is_err());
    }
}
