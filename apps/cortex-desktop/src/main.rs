use cortex_desktop::{fake_backend::FakeBackend, run_mcp, screenshot, ui_bridge, MainWindow};
use slint::ComponentHandle;
use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("mcp") {
        run_mcp();
    }
    // `--demo` (default for now): in-memory backend with seeded data.
    let backend = Arc::new(if args.iter().any(|a| a == "--empty") { FakeBackend::empty() } else { FakeBackend::demo() });
    if let Some(i) = args.iter().position(|a| a == "--screenshot") {
        let path = args.get(i + 1).cloned().expect("--screenshot <path>");
        let opts = screenshot::Options::from_args(&args);
        screenshot::run(backend, &path, &opts);
        return;
    }
    let win = MainWindow::new().expect("create window");
    let _controller = ui_bridge::attach(&win, backend);
    if args.iter().any(|a| a == "--light") {
        win.global::<cortex_desktop::Theme>().set_dark(false);
    }
    win.run().expect("run event loop");
}
