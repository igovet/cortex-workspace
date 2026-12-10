//! A dev-only demonstration of the Board card crossing, for screen recordings: the
//! shell with the seeded demonstration workspace on the machine Board, where the task
//! "Fix the login form" moves between Working and Review on a fixed schedule through a
//! seeded board refresh (`Seed::board_update`). It is an example, never part of the app.
//!
//! Run it only on a private display (for example a private authenticated Xvfb):
//!
//! ```text
//! cargo run --locked --offline -p cortex-workspace-slint-desktop --example native_board_crossing -- \
//!     [--size 1280x800] [--light] [--reduced-motion] [--period-ms 1500] [--quit-after-ms 9000]
//! ```
//!
//! The first move happens one period after the window shows; the window closes itself
//! after `--quit-after-ms` (12 s by default).

use cortex_workspace_slint_desktop::shell::{seed, Shell, ShellOptions, ShellStorage};
use slint::{ComponentHandle, Timer, TimerMode};
use std::{cell::RefCell, env, time::Duration};
use workspace_slint_ui::Typography;

struct Args {
    size: (f32, f32),
    dark: bool,
    reduced: bool,
    period: u64,
    quit_after: u64,
}

fn args() -> Result<Args, String> {
    let mut out = Args {
        size: (1280., 800.),
        dark: true,
        reduced: false,
        period: 1500,
        quit_after: 12_000,
    };
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--size" => {
                let size = value("--size")?;
                out.size = size
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                    .ok_or_else(|| format!("bad size {size}"))?;
            }
            "--light" => out.dark = false,
            "--reduced-motion" => out.reduced = true,
            "--period-ms" => {
                out.period = value("--period-ms")?
                    .parse()
                    .map_err(|_| "bad --period-ms")?
            }
            "--quit-after-ms" => {
                out.quit_after = value("--quit-after-ms")?
                    .parse()
                    .map_err(|_| "bad --quit-after-ms")?
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(out)
}

fn main() {
    let args = args().unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2);
    });
    if env::var_os("DISPLAY").is_none() && env::var_os("WAYLAND_DISPLAY").is_none() {
        eprintln!("No display: run this on a private display (for example a private Xvfb).");
        std::process::exit(2);
    }
    let shell = Shell::new(
        ShellOptions {
            size: Some(args.size),
            dark: args.dark,
            startup: false,
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    shell.window().global::<Typography>().set_text_scale(1.);
    workspace_slint_ui::set_reduced_motion(shell.window(), args.reduced);
    let demo = seed::demo();
    for event in demo.events() {
        shell.accept(&event);
    }
    shell.open_href("/m/local/board");
    shell.window().show().unwrap();

    // Each refresh is the change from the board as last delivered.
    let delivered = RefCell::new(demo);
    let review = RefCell::new(false);
    let mover = Timer::default();
    let target = shell.clone();
    mover.start(
        TimerMode::Repeated,
        Duration::from_millis(args.period),
        move || {
            let status = if *review.borrow() {
                "working"
            } else {
                "review"
            };
            *review.borrow_mut() = status == "review";
            let mut seed = delivered.borrow_mut();
            let mut tasks = seed.boards[0].1.clone();
            tasks[0] = seed::task("t1", "alpha", "Fix the login form", status, None);
            target.accept(&seed.board_update("alpha", &tasks));
            seed.boards[0].1 = tasks;
            println!("MOVED t1 to {status}");
        },
    );
    Timer::single_shot(Duration::from_millis(args.quit_after), || {
        let _ = slint::quit_event_loop();
    });
    slint::run_event_loop().unwrap();
}
