//! `cortex-owner-tools <command> <args...>`: one owner command per process
//! (settings API, setup, task timings, ACP smoke, client recipes, maintenance).
use std::io::Write;

fn main() {
    // `setup` and `config` write the native Codex launcher naming this binary,
    // so it must also be that launcher's interpreter.
    workspace_service::native_codex_runtime::dispatch();
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    let Some((stdout, code)) = cortex_owner_tools::run(&command, &rest) else {
        eprintln!(
            "usage: cortex-owner-tools <{}> <args...>",
            cortex_owner_tools::COMMANDS
                .iter()
                .chain(cortex_owner_tools::setup_commands::COMMANDS.iter())
                .chain(cortex_owner_tools::dev_tools::COMMANDS.iter())
                .copied()
                .collect::<Vec<_>>()
                .join("|")
        );
        std::process::exit(2);
    };
    let mut out = std::io::stdout().lock();
    if out
        .write_all(stdout.as_bytes())
        .and_then(|()| out.flush())
        .is_err()
    {
        std::process::exit(1);
    }
    std::process::exit(code);
}
