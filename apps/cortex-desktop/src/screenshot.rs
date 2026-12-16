//! Debug helper: `cortex-desktop --screenshot out.png [--light] [--view project|task|task2|new-task|dialog] [--size WxH]`
//! renders the window once and writes a PNG.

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
        Self { light: args.iter().any(|a| a == "--light"), view: val("--view").unwrap_or_else(|| "project".into()), size }
    }
}

pub fn run(backend: Arc<dyn Backend>, path: &str, opts: &Options) {
    let win = MainWindow::new().expect("window");
    win.global::<Theme>().set_dark(!opts.light);
    win.window().set_size(PhysicalSize::new(opts.size.0, opts.size.1));
    let _c = ui_bridge::attach(&win, backend);
    match opts.view.as_str() {
        "task" => win.invoke_open_task("t_1".into()),
        "task2" => win.invoke_open_task("t_2".into()),
        "new-task" => win.invoke_open_new_task(),
        "dialog" => win.set_dialog_open(true),
        _ => {}
    }
    win.show().expect("show");
    let path = path.to_string();
    let weak = win.as_weak();
    slint::Timer::single_shot(Duration::from_millis(700), move || {
        if let Some(w) = weak.upgrade() {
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
