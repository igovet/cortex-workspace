use cortex_desktop::{app_backend::AppBackend, fake_backend::FakeBackend, screenshot, ui_bridge, view_model::Backend, MainWindow};
use slint::ComponentHandle;
use std::sync::Arc;

const APP_ID: &str = "dev.cortex.workspace.next";

/// Engines reach the cortex tools through `cortex-desktop mcp`; stdout carries only JSON-RPC there,
/// so this must run before anything else that could print.
fn run_mcp() -> ! {
    std::process::exit(cortex_tools::run_mcp_from_env());
}

fn real_backend() -> Arc<dyn Backend> {
    match cortex_app::App::open(cortex_store::Home::from_env()) {
        Ok(app) => Arc::new(AppBackend::new(app)),
        Err(e) => {
            eprintln!("cortex-desktop: cannot open the workspace: {e}");
            std::process::exit(1);
        }
    }
}

fn demo_backend(args: &[String]) -> Arc<dyn Backend> {
    Arc::new(if args.iter().any(|a| a == "--empty") { FakeBackend::empty() } else { FakeBackend::demo() })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("mcp") {
        run_mcp();
    }
    let backend = if args.iter().any(|a| a == "--demo") { demo_backend(&args) } else { real_backend() };
    if let Some(i) = args.iter().position(|a| a == "--screenshot") {
        let path = args.get(i + 1).cloned().expect("--screenshot <path>");
        let opts = screenshot::Options::from_args(&args);
        screenshot::run(backend, &path, &opts);
        return;
    }
    let win = MainWindow::new().expect("create window");
    let _ = slint::set_xdg_app_id(APP_ID);
    let _controller = ui_bridge::attach(&win, backend);
    if args.iter().any(|a| a == "--light") {
        win.global::<cortex_desktop::Theme>().set_dark(false);
    }
    win.run().expect("run event loop");
}
