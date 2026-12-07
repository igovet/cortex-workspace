//! Secret-free stdio relay; no runtime/store creation.
#[tokio::main]
async fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() != 2 {
        std::process::exit(64)
    }
    if cortex_engine::broker::relay(std::path::Path::new(&args[1]))
        .await
        .is_err()
    {
        eprintln!("cortex MCP relay refused");
        std::process::exit(65)
    }
    // Exit here: dropping the runtime would wait for the blocking stdin read, which
    // only ends when the engine closes its pipe, and the engine waits for this relay.
    std::process::exit(0)
}
