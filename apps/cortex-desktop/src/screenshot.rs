//! Debug helper: `cortex-desktop --screenshot out.png [--demo] [--light] [--size WxH] [--wait-ms N]
//! [--view project|task|task2|task3|task-first|new-task|dialog|dialog-error|banner] [--seed-project NAME=DIR] [--seed-task GOAL]`
//! renders the window once and writes a PNG. The `--seed-*` flags create data through the backend
//! first (for screenshots of the real application against a temporary `CORTEX_HOME`).

use crate::{ui_bridge, MainWindow, Theme};
use crate::view_model::Backend;
use slint::{ComponentHandle, PhysicalSize};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Options {
    pub light: bool,
    pub view: String,
    pub size: (u32, u32),
    pub wait_ms: u64,
    /// `(name, dir)` created before the window opens.
    pub seed_project: Option<(String, String)>,
    pub seed_task: Option<String>,
}

impl Options {
    pub fn from_args(args: &[String]) -> Self {
        let val = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
        let size = val("--size")
            .and_then(|s| {
                let (w, h) = s.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            })
            .unwrap_or((1280, 820));
        Self {
            light: args.iter().any(|a| a == "--light"),
            view: val("--view").unwrap_or_else(|| "project".into()),
            size,
            wait_ms: val("--wait-ms").and_then(|v| v.parse().ok()).unwrap_or(700),
            seed_project: val("--seed-project").and_then(|v| v.split_once('=').map(|(n, d)| (n.to_string(), d.to_string()))),
            seed_task: val("--seed-task"),
        }
    }
}

pub fn run(backend: Arc<dyn Backend>, path: &str, opts: &Options) {
    let win = MainWindow::new().expect("window");
    win.global::<Theme>().set_dark(!opts.light);
    win.window().set_size(PhysicalSize::new(opts.size.0, opts.size.1));
    let mut seeded_task = None;
    if let Some((name, dir)) = &opts.seed_project {
        let project = backend.create_project(name, dir).expect("seed project");
        if let Some(goal) = &opts.seed_task {
            seeded_task = Some(backend.create_task(&project.id, goal).expect("seed task"));
        }
    }
    let c = ui_bridge::attach(&win, backend.clone());
    c.wait_idle();
    match opts.view.as_str() {
        "task-first" => {
            let id = seeded_task.or_else(|| {
                let p = backend.list_projects().ok()?.into_iter().next()?;
                backend.list_tasks(&p.id).ok()?.into_iter().next().map(|t| t.id)
            });
            win.invoke_open_task(id.expect("a task to open").as_str().into());
        }
        "task" => win.invoke_open_task("t_1".into()),
        "task2" => win.invoke_open_task("t_2".into()),
        "task3" => win.invoke_open_task("t_3".into()),
        "new-task" => win.invoke_open_new_task(),
        "dialog" => win.set_dialog_open(true),
        "dialog-error" => {
            win.set_dialog_open(true);
            win.set_dialog_name("Новый".into());
            win.set_dialog_root("/нет/такой/папки".into());
            win.invoke_create_project("Новый".into(), "/нет/такой/папки".into());
        }
        // Demo only: answering with a stale question id fails and shows the banner.
        "banner" => {
            win.invoke_open_task("t_1".into());
            c.wait_idle();
            win.invoke_answer_question("stale".into(), "x".into());
        }
        _ => {}
    }
    c.wait_idle();
    win.show().expect("show");
    let path = path.to_string();
    let weak = win.as_weak();
    slint::Timer::single_shot(Duration::from_millis(opts.wait_ms), move || {
        if let Some(w) = weak.upgrade() {
            c.drain();
            match w.window().take_snapshot() {
                Ok(buf) => write_png(&path, buf.width(), buf.height(), buf.as_bytes()),
                Err(e) => eprintln!("snapshot failed: {e}"),
            }
        }
        let _ = slint::quit_event_loop();
    });
    slint::run_event_loop().expect("event loop");
}

fn write_png(path: &str, w: u32, h: u32, rgba: &[u8]) {
    let file = std::fs::File::create(path).expect("create png");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().expect("png header").write_image_data(rgba).expect("png data");
}
