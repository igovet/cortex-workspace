//! Run through `bash scripts/native-screen-check.sh TASK_KEY`.
//! The parent checks every case on Slint's testing backend. Each capture process
//! repeats the same case in a real winit window using X11 and the software renderer.

mod evidence;
mod scenarios;

use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
use scenarios::Case;
use slint::winit_030::winit::{
    event::WindowEvent,
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::ComponentHandle;
use std::cell::Cell;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

const SETTLE: Duration = Duration::from_millis(300);
const IDLE: Duration = Duration::from_millis(500);

fn check_geometry(cases: &[Case]) {
    init_no_event_loop();
    for &case in cases {
        println!("CHECK testing {}", case.file());
        let shell = case.shell();
        shell.window().show().unwrap();
        mock_elapsed_time(Duration::ZERO);
        case.setup(&shell);
        mock_elapsed_time(SETTLE);
        case.check(&shell);
        case.after_capture(&shell);
        shell.window().hide().unwrap();
    }
}

fn select_private_x11() {
    // Fail before creating any window if invoked outside the private launcher.
    assert_eq!(
        env::var("DISPLAY").ok(),
        env::var("CORTEX_SCREEN_CHECK_DISPLAY").ok()
    );
    assert!(env::var("CORTEX_SCREEN_CHECK_DISPLAY").is_ok());
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()
        .unwrap();
}

fn capture(case: Case, path: PathBuf) {
    select_private_x11();
    let shell = Rc::new(case.shell());
    // Stills show settled states, not a random phase of a continuously pulsing
    // indicator. Geometry checks and transition clips keep their normal motion.
    workspace_slint_ui::set_reduced_motion(shell.window(), true);
    shell.window().show().unwrap();
    let seen = Rc::new(Cell::new(false));
    let finished = seen.clone();
    let stage = shell.clone();
    slint::Timer::single_shot(SETTLE, move || {
        let w = stage.window().window();
        let x11 = w.with_winit_window(|native| {
            matches!(
                native.window_handle().map(|handle| handle.as_raw()),
                Ok(RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_))
            )
        });
        assert_eq!(x11, Some(true), "capture did not open an X11 window");

        case.setup(&stage);
        let stage = stage.clone();
        let path = path.clone();
        let seen = seen.clone();
        slint::Timer::single_shot(SETTLE, move || {
            case.check(&stage);
            let w = stage.window().window();
            evidence::snapshot(w, &path, case.size);
            case.after_capture(&stage);
            if case.check_idle() {
                let seen = seen.clone();
                check_idle(w, case, move || finish(&seen));
            } else {
                finish(&seen);
            }
        });
    });
    slint::run_event_loop().unwrap();
    assert!(
        finished.get(),
        "window closed before capture/check completed"
    );
    shell.window().hide().unwrap();
}

// Winit's Linux X11 draw path consumes RedrawRequested events. Count those
// rather than repeatedly calling take_snapshot, which itself renders a frame.
// Force one redraw before the idle interval to prove the observer is attached.
fn check_idle(w: &slint::Window, case: Case, done: impl Fn() + 'static) {
    let events = Rc::new(Cell::new(0));
    let count = events.clone();
    w.on_winit_window_event(move |_, event| {
        if matches!(event, WindowEvent::RedrawRequested) {
            count.set(count.get() + 1);
        }
        EventResult::Propagate
    });
    w.request_redraw();
    let done = Rc::new(done);
    slint::Timer::single_shot(SETTLE, move || {
        assert!(
            events.replace(0) > 0,
            "redraw counter did not see the control frame"
        );
        let events = events.clone();
        let done = done.clone();
        slint::Timer::single_shot(IDLE, move || {
            assert_eq!(events.get(), 0, "redraws with no input or fixture changes");
            println!(
                "IDLE {}: 0 X11 redraw events in {} ms",
                case.file(),
                IDLE.as_millis()
            );
            done();
        });
    });
}

fn finish(flag: &Cell<bool>) {
    flag.set(true);
    slint::quit_event_loop().unwrap();
}

fn run(out: &Path, task_key: &str, cases: &[Case]) {
    assert!(!cases.is_empty());
    check_geometry(cases);
    let this = env::current_exe().unwrap();
    for (index, case) in cases.iter().enumerate() {
        let file = case.file();
        println!("CAPTURE X11 {file}");
        let result = Command::new(&this)
            .arg("--capture")
            .arg(index.to_string())
            .arg(out.join(&file))
            .status()
            .expect("start capture process");
        assert!(result.success(), "capture {file} failed: {result}");
    }
    evidence::write_manifest(out, task_key, cases);
}

fn main() {
    let cases = scenarios::cases();
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [mode, index, png] if mode == "--capture" => capture(
            cases[index.to_str().unwrap().parse::<usize>().unwrap()],
            png.into(),
        ),
        [mode, clip] if mode == "--record" => {
            select_private_x11();
            scenarios::record(clip.to_str().unwrap());
        }
        [mode, key, out] if mode == "--verify" => {
            if key == "s05" {
                evidence::verify_s05_inventory(Path::new(out));
            }
            evidence::verify(Path::new(out), key.to_str().unwrap(), &cases);
        }
        [mode, key, out] if mode == "--run" => run(Path::new(out), key.to_str().unwrap(), &cases),
        _ => {
            eprintln!("Use bash scripts/native-screen-check.sh [--verify] TASK_KEY");
            std::process::exit(2);
        }
    }
}
