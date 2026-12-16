mod project_release_cli;
mod release_cli;

use std::path::PathBuf;
use workspace_service::{
    dev_extraction::DevExtraction,
    native_preflight::{self, DockerProbe},
    Config, LaunchSpec, Service,
};

fn main() {
    if std::env::args().nth(1).as_deref()
        == Some(workspace_service::native_command_credential::PAYLOAD)
    {
        let mode = std::env::args().nth(2).unwrap_or_default();
        std::process::exit(workspace_service::native_command_credential::dispatch_payload(&mode));
    }
    if std::env::args().nth(1).as_deref() == Some("register-command-credential") {
        if workspace_service::native_command_credential::register(
            &std::env::args().skip(2).collect::<Vec<_>>(),
        ) {
            return;
        }
        eprintln!("Credential registration requires an owner terminal, a project path, a reference name, and a permitted HTTPS URL.");
        std::process::exit(2);
    }
    // Before any thread exists: every process this service starts inherits it.
    workspace_service::launch::default_build_parallelism();
    workspace_service::native_codex_runtime::dispatch();
    // A side-chat session's read-only project files server.
    workspace_service::side_chat_files::dispatch();
    // `sudo`'s askpass helper and the `sudo` shim of host commands.
    workspace_service::native_askpass::dispatch();
    // A command supervisor starts its own I/O runtime after its launch handshake.
    if std::env::args().nth(1).as_deref()
        == Some(workspace_service::native_command_supervisor::MODE)
    {
        std::process::exit(
            if workspace_service::native_command_supervisor::run().is_ok() {
                0
            } else {
                1
            },
        );
    }
    service_main();
}

/// The async runtime is built here, not by `#[tokio::main]`: dropping a runtime waits
/// without bound for every blocking thread it started (a stalled read, a child wait),
/// which can hold a stopping service until systemd's SIGKILL. After an orderly stop the
/// runtime is released within `RELEASE_BOUND` and the process exits.
fn service_main() {
    // Opt-in storage queue counters for load measurements (no SQL text or ids).
    if cortex_core::store::telemetry::enabled() {
        std::thread::spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(10));
            eprintln!("storage telemetry: {:?}", cortex_core::store::telemetry::snapshot());
        });
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            eprintln!("workspace-service: startup_or_service_failed");
            std::process::exit(1);
        }
    };
    let Some(progress) = runtime.block_on(service_entry()) else {
        return;
    };
    let release = std::time::Instant::now();
    runtime.shutdown_timeout(workspace_service::shutdown_progress::RELEASE_BOUND);
    progress.note("runtime_release", "done", release.elapsed());
    progress.note("exit", "done", std::time::Duration::ZERO);
}

/// The stage log of an orderly stop, `None` for every other ending.
type Stopped = Option<std::sync::Arc<workspace_service::shutdown_progress::Progress>>;

async fn service_entry() -> Stopped {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("release-qualification"))
    {
        if let Err(e) = release_cli::execute(std::env::args_os().skip(2).collect()).await {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return None;
    }
    if std::env::args().nth(1).as_deref() == Some("project-release") {
        let args: Vec<_> = std::env::args().skip(2).collect();
        let status = match project_release_cli::run(&args).await {
            Ok(status) => status,
            Err(error) => {
                eprintln!(
                    "{}: {error}",
                    workspace_protocol::channel::current().service_binary
                );
                1
            }
        };
        std::process::exit(status);
    }
    if std::env::args().nth(1).as_deref() == Some("--native-maintenance-worker") {
        let args: Vec<_> = std::env::args_os().skip(2).collect();
        let ok = if args.len() == 2 {
            workspace_service::maintenance_worker(
                std::path::Path::new(&args[0]),
                &args[1].to_string_lossy(),
            )
            .await
            .is_ok()
        } else {
            false
        };
        std::process::exit(if ok { 0 } else { 1 });
    }
    match run().await {
        Ok(stopped) => stopped,
        Err(_) => {
            // Never publish child diagnostics, environment or command lines.
            eprintln!("workspace-service: startup_or_service_failed");
            std::process::exit(1);
        }
    }
}
async fn run() -> std::io::Result<Stopped> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // The same shipped binary is the ancestry-authenticated secret-free MCP relay.
    // Its broker validates endpoint ownership/token/engine ancestry before forwarding.
    if args.len() == 1 {
        let relayed = cortex_engine::broker::relay(std::path::Path::new(&args[0])).await;
        // End the process here. Returning would drop the runtime, which waits for the
        // relay's blocking stdin read: with the broker gone and the engine waiting for
        // this relay's reply, neither side would ever close its pipe and the engine
        // process (and so its recovery) would stay held forever.
        if relayed.is_err() {
            eprintln!("workspace-service: startup_or_service_failed");
        }
        std::process::exit(i32::from(relayed.is_err()));
    }
    let extraction = DevExtraction::from_env()?;
    let docker = preflight_mode(&args, extraction.is_some())?;
    let marketplace = matches!(docker, DockerProbe::MarketplaceQualification);
    let seeded_native = matches!(docker, DockerProbe::SeededNative);
    let checkout = runtime_root(PathBuf::from(&args[1]), extraction.as_ref())?;
    if seeded_native && !checkout.join(".git").exists() {
        return Err(std::io::Error::other("explicit_checkout_required"));
    }
    // Workers of a test-first baseline node run the runtime's assertion helper from here.
    cortex_core::assignment_brief::set_runtime_root(checkout.clone());
    let mut launch = LaunchSpec::native(checkout)?;
    if let Some(extraction) = &extraction {
        launch = launch.with_dev_extraction(extraction);
    }
    let config = Config::for_user(PathBuf::from(&args[0]), launch)?;
    // The service's own temporary files, and those of every process that inherits its
    // environment, live in a private directory of its state directory: orchestration
    // never writes to the system /tmp or /var/tmp. Work for a project uses that
    // project's own `.tmp`.
    workspace_service::service_tmp::adopt(&config.state_dir)?;
    // The owner's tool search path: read from their shell in the background, never
    // blocking or failing start.
    if !seeded_native {
        workspace_service::tool_path::start(&config.state_dir);
    }
    if let Some(extraction) = &extraction {
        if marketplace || std::env::var_os("CORTEX_WORKSPACE_QUALIFICATION_VERIFIER").is_some() {
            // This also checks the exact extracted Dev binary and the launcher's
            // disposable project root and fixture before Marketplace mode can run.
            match extraction
                .qualification_verifier(&config.allowed_root)
                .await
            {
                Ok(receipt) => println!("qualification_nested_verifier={receipt}"),
                Err(_) => {
                    eprintln!("workspace-service: qualification_nested_verifier_failed");
                    return Err(std::io::Error::other(
                        "qualification_nested_verifier_failed",
                    ));
                }
            }
        }
    }
    // Bind the policy before the background pass or any task can run.
    native_preflight::warm(docker)?;
    if marketplace {
        println!("qualification_docker_preflight=not_applicable");
    }
    let (service, renewal) = {
        let environment =
            workspace_service::native_routes::RouteEnvironment::for_workspace(&config)
                .map_err(|e| std::io::Error::other(e.code()))?;
        workspace_service::store_locations::configure(&environment.state)
            .map_err(|e| std::io::Error::other(e.code()))?;
        if seeded_native {
            (Service::bind_seeded_native(config).await?, None)
        } else {
            // Route selection renews authenticated plan and credit evidence independently
            // of Settings. The seeded service must never bind that reader.
            let renewal = Renewal(
                workspace_service::native_routes::credit_renewal::bind_service(&config)
                    .map_err(|e| std::io::Error::other(e.code()))?,
            );
            let service = Service::bind_native(
                config,
                std::sync::Arc::new(workspace_service::native_routes::ConfiguredRoutes {
                    environment,
                    relay: std::env::current_exe()?,
                }),
            )
            .await?;
            (service, Some(renewal))
        }
    };
    if !seeded_native {
        // Remote access never keeps the service from running: remote.status reports failures.
        service.start_remote().await;
        service.start_owner_actions();
        service.start_mcp_signin();
        // An extracted run must not use the installed desktop notification activation path.
        if extraction.is_none() {
            service.start_notifications().await;
        }
        // Remove budgeted verification slices of a service that was killed.
        let _ = tokio::task::spawn_blocking(workspace_service::native_command_budget::sweep_stale)
            .await;
    }
    let mut server = tokio::spawn(service.clone().serve());
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = &mut server => {
            // A `service.stop` request ends the serve loop after its own orderly stop;
            // the runtime is then released under the same bound.
            let progress = service.stop_progress();
            return result
                .map_err(|_| std::io::Error::other("server_failed"))?
                .map(|()| progress.begun().then_some(progress));
        }
        _ = term.recv() => (),
        _ = tokio::signal::ctrl_c() => (),
    }
    let progress = service.stop_progress();
    // The stop clock and the last-resort exit start with the signal.
    workspace_service::shutdown_progress::arm_forced_exit(progress.clone());
    drop(renewal);
    bounded_stop(&service).await?;
    // The serve loop ends its connections and background passes once the stop settled.
    progress
        .stage(
            "server_loop",
            std::time::Duration::from_secs(1),
            &mut server,
        )
        .await;
    server.abort();
    drop(service);
    Ok(Some(progress))
}

/// Orderly stop within the unit's stop timeout (`TimeoutStopSec=30s`), one logged stage
/// at a time (`shutdown_progress`). Commands still running in budgeted slices are killed
/// first (kernel writes only), so settling them never waits on a running build; whatever
/// the slower stages have not finished when their bounds end is left to the next start,
/// which recovers it from the store.
async fn bounded_stop(service: &Service) -> std::io::Result<()> {
    let progress = service.stop_progress();
    let slices = std::time::Instant::now();
    workspace_service::native_command_budget::settle_all();
    progress.note("command_slices", "done", slices.elapsed());
    match tokio::time::timeout(progress.remaining(), service.stop()).await {
        Ok(result) => result,
        Err(_) => {
            progress.note(
                progress.current(),
                "stop_bound_reached",
                std::time::Duration::ZERO,
            );
            Ok(())
        }
    }
}

/// The service's authenticated plan and credit reader for its state root: ended at
/// shutdown (no pass starts, a running one stops starting reads) and on any exit.
struct Renewal(PathBuf);
impl Renewal {
    fn end(&self) {
        workspace_service::native_routes::credit_renewal::unbind(&self.0);
    }
}
impl Drop for Renewal {
    fn drop(&mut self) {
        self.end();
    }
}

// Trusted native/systemd launch only, never socket or webview arguments.
fn preflight_mode(args: &[std::ffi::OsString], extracted: bool) -> std::io::Result<DockerProbe> {
    match args {
        [_, _] => Ok(DockerProbe::Enabled),
        [_, _, flag] if extracted && flag == "--mcp-marketplace-qualification" => {
            Ok(DockerProbe::MarketplaceQualification)
        }
        [_, _, flag]
            if !extracted
                && flag == "--seeded-native-no-engine"
                && workspace_protocol::channel::current().is_dev() =>
        {
            Ok(DockerProbe::SeededNative)
        }
        _ => Err(std::io::Error::other("expected allowed-root runtime-root")),
    }
}

fn runtime_root(
    requested: PathBuf,
    extraction: Option<&DevExtraction>,
) -> std::io::Result<PathBuf> {
    if let Some(extraction) = extraction {
        extraction.validate_runtime(&requested)?;
        return Ok(requested);
    }
    // With no Dev opt-in, preserve the source checkout and installed package paths.
    if !requested.is_absolute() || !requested.is_dir() {
        return Err(std::io::Error::other("explicit_checkout_required"));
    }
    let root = requested.canonicalize()?;
    let bundled = PathBuf::from("/usr/lib")
        .join(&workspace_protocol::channel::current().package)
        .join("runtime");
    if !root.join(".git").exists()
        && !(root == bundled && root.join("runtime-payload.json").is_file())
    {
        return Err(std::io::Error::other("channel_runtime_required"));
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::{preflight_mode, runtime_root, DockerProbe};

    #[test]
    fn marketplace_preflight_requires_an_explicit_extracted_dev_launch() {
        let mut args = ["/projects", "/runtime"]
            .map(std::ffi::OsString::from)
            .to_vec();
        for extracted in [false, true] {
            assert!(matches!(
                preflight_mode(&args, extracted),
                Ok(DockerProbe::Enabled)
            ));
        }
        args.push("--mcp-marketplace-qualification".into());
        assert!(preflight_mode(&args, false).is_err());
        assert!(matches!(
            preflight_mode(&args, true),
            Ok(DockerProbe::MarketplaceQualification)
        ));
        args[2] = "--seeded-native-no-engine".into();
        assert!(preflight_mode(&args, true).is_err());
        assert_eq!(
            matches!(preflight_mode(&args, false), Ok(DockerProbe::SeededNative)),
            workspace_protocol::channel::current().is_dev()
        );
        args[2] = "--unknown-qualification".into();
        assert!(preflight_mode(&args, true).is_err());
    }
    use std::{fs, os::unix::fs::DirBuilderExt};

    /// The released runtime abandons a blocking thread that never returns (a stalled read,
    /// a child wait) instead of holding the stopping process until systemd's SIGKILL.
    #[test]
    fn the_runtime_release_does_not_wait_for_a_stalled_blocking_thread() {
        use workspace_service::shutdown_progress::RELEASE_BOUND;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        runtime.block_on(async {
            drop(tokio::task::spawn_blocking(move || {
                let _ = stalled.recv();
            }));
        });
        let started = std::time::Instant::now();
        runtime.shutdown_timeout(RELEASE_BOUND);
        assert!(started.elapsed() < RELEASE_BOUND + std::time::Duration::from_secs(1));
        drop(release);
    }

    #[test]
    fn an_extracted_runtime_without_opt_in_is_not_an_installed_bundle() {
        let path = std::env::temp_dir().join(format!("cw-no-relocation-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        fs::write(path.join("runtime-payload.json"), b"{}").unwrap();
        let denied = runtime_root(path.clone(), None);
        fs::create_dir(path.join(".git")).unwrap();
        let source = runtime_root(path.clone(), None);
        fs::remove_dir_all(&path).unwrap();
        assert_eq!(denied.unwrap_err().to_string(), "channel_runtime_required");
        assert_eq!(source.unwrap(), path);
    }
}
