//! Opt-in, in-flight sharing of offline checks over private immutable input bytes.
//! Ordinary host commands are never eligible: their ambient inputs are unbounded.
use crate::native_effects;
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::Duration,
};
use tokio::sync::watch;

const PREFIX: &str = "cortex-verify-container";
const IMAGE_ENV: &str = "CORTEX_SHARED_VERIFICATION_IMAGE";
const LIMIT: u64 = 256 * 1024 * 1024;
fn refused() -> CoreError {
    CoreError::Refused("shared_verification_unavailable")
}
fn valid_image(image: &str) -> bool {
    image.strip_prefix("sha256:").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
#[derive(Clone)]
pub(super) struct Spec {
    image: String,
    argv: Vec<String>,
}
pub(super) fn selection(argv: &[String]) -> CoreResult<Option<Spec>> {
    if argv.first().map(String::as_str) != Some(PREFIX) {
        return Ok(None);
    }
    let [_, image, separator, command @ ..] = argv else {
        return Err(refused());
    };
    if !valid_image(image)
        || separator != "--"
        || command.first().map(String::as_str) != Some("cargo")
        || crate::native_cargo::selection(command).is_none()
        || command.iter().any(|a| a.contains('\0'))
    {
        return Err(refused());
    }
    // The model's plan cannot authorize a privileged daemon or an image. This
    // is an explicit service-start setting, outside the model's tool contracts.
    if std::env::var(IMAGE_ENV).ok().as_deref() != Some(image) {
        return Err(refused());
    }
    Ok(Some(Spec {
        image: image.clone(),
        argv: command.to_vec(),
    }))
}
struct Scratch {
    path: PathBuf,
    removable: bool,
}
impl Scratch {
    /// A private directory below the verified project's own `.tmp`, never the system `/tmp`.
    fn new(project: &Path) -> CoreResult<Self> {
        let path = cortex_core::project_tmp::scratch(project, "shared")?;
        Ok(Self {
            path,
            removable: true,
        })
    }
}
#[cfg(test)]
impl Scratch {
    /// A disposable fixture directory (a project or a host-only input) for a test.
    fn fixture() -> CoreResult<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let path = std::env::temp_dir().join(format!(
            "cortex-shared-fixture-{}",
            native_effects::identity()?
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self {
            path,
            removable: true,
        })
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.removable {
            return;
        }
        // Snapshot directories are read-only while used by Docker.
        fn writable(path: &Path) {
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        writable(&entry.path());
                    }
                }
            }
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        }
        writable(&self.path);
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
fn docker(config: &Path) -> CoreResult<tokio::process::Command> {
    let meta = std::fs::metadata("/usr/bin/docker")?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 || !meta.is_file() {
        return Err(refused());
    }
    let socket = std::fs::metadata("/var/run/docker.sock")?;
    if socket.uid() != 0 || !socket.file_type().is_socket() {
        return Err(refused());
    }
    let mut command = tokio::process::Command::new("/usr/bin/docker");
    command
        .env_clear()
        .env("HOME", config)
        .env("PATH", "/usr/bin:/bin")
        .args(["--host", "unix:///var/run/docker.sock", "--config"])
        .arg(config);
    Ok(command)
}
async fn image_available(spec: &Spec, config: &Path) -> CoreResult<()> {
    let mut command = docker(config)?;
    command.args(["image", "inspect", "--format", "{{json .}}", &spec.image]);
    let (_, cancel) = watch::channel(false);
    let output =
        native_effects::capture_limited(command, Duration::from_secs(15), cancel, 65536, false)
            .await?;
    if !output.complete || output.truncated || output.code != Some(0) {
        return Err(refused());
    }
    let image: Value = serde_json::from_slice(&output.stdout)?;
    if image["Id"] != spec.image
        || image["Config"]["Volumes"]
            .as_object()
            .is_some_and(|v| !v.is_empty())
    {
        return Err(refused());
    }
    Ok(())
}
pub(super) async fn preflight(root: &Path, spec: &Spec) -> CoreResult<()> {
    let scratch = Scratch::new(root)?;
    image_available(spec, &scratch.path).await
}

struct Inputs {
    scratch: Scratch,
    snapshot: PathBuf,
    key: String,
    source_digest: String,
}
async fn inputs_bound(
    root: PathBuf,
    spec: &Spec,
    expected: BTreeMap<String, String>,
) -> CoreResult<Inputs> {
    let (observed, manifest, raw) = native_effects::observe_review_manifest(root.clone()).await?;
    let manifest = manifest.ok_or_else(refused)?;
    let source_digest = observed.project_digest.ok_or_else(refused)?;
    let root2 = root.clone();
    let source2 = source_digest.clone();
    let image = spec.image.clone();
    let argv = spec.argv.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let scratch = Scratch::new(&root2)?;
        let snapshot = scratch.path.join("source");
        std::fs::create_dir(&snapshot)?;
        if snapshot.to_str().is_none_or(|p| p.contains([',', '\n', '\r'])) { return Err(refused()); }
        let files = copy_source(&root2, &snapshot, &manifest, &raw, &expected)?;
        fn seal(path: &Path) -> std::io::Result<()> {
            for entry in std::fs::read_dir(path)? { let entry = entry?; if entry.file_type()?.is_dir() { seal(&entry.path())?; } }
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555))
        }
        seal(&snapshot)?;
        let key = format!("{:x}", Sha256::digest(serde_json::to_vec(&json!({"version":2,"image":image,"argv":argv,"source":source2,"files":files,"directories":manifest.keys().filter(|p| p.ends_with('/')).collect::<Vec<_>>(),"profile":"offline-private-v2"}))?));
        Ok::<_, CoreError>(Inputs { scratch, snapshot, key, source_digest:source2 })
    }).await.map_err(|_| refused())??;
    if native_effects::observe_digest(root).await? != source_digest {
        return Err(refused());
    }
    Ok(prepared)
}

#[cfg(test)]
async fn inputs(root: PathBuf, spec: &Spec) -> CoreResult<Inputs> {
    inputs_bound(root, spec, BTreeMap::new()).await
}

/// Materialize regular files and empty directories from a complete checkout witness.
/// A copied file has the witnessed bytes and executable bit, with writes disabled.
pub(super) fn copy_source(
    root: &Path,
    snapshot: &Path,
    manifest: &BTreeMap<String, String>,
    raw: &BTreeMap<String, String>,
    expected_paths: &BTreeMap<String, String>,
) -> CoreResult<BTreeMap<String, (String, u32)>> {
    let protected = crate::native_sandbox::indexed_project_secrets(root)?;
    let root_dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    let mut bytes = 0u64;
    let mut files = BTreeMap::new();
    for (path, expected_identity) in manifest {
        let relative = Path::new(path);
        if relative.components().any(|c| !matches!(c, Component::Normal(_)))
            || relative.components().any(|c| matches!(c, Component::Normal(name) if crate::native_sandbox::secret_name(name)
                || [".git", ".cortex", ".cortex-dev", ".cortex-dev-owner.json", ".cortex-workspace-dev.json"].iter().any(|entry| name == *entry)))
            || protected.iter().any(|p| root.join(relative).starts_with(p))
        { return Err(refused()); }
        let destination = snapshot.join(relative);
        let mut input = native_effects::open_snapshot_path(&root_dir, path)?;
        let metadata = input.metadata()?;
        if path.ends_with('/') && metadata.is_dir() {
            std::fs::create_dir_all(&destination)?;
            continue;
        }
        let expected = raw.get(path).ok_or_else(refused)?;
        if !metadata.is_file() || bytes.saturating_add(metadata.len()) > LIMIT {
            return Err(refused());
        }
        let mut content = Vec::new();
        (&mut input)
            .take(metadata.len() + 1)
            .read_to_end(&mut content)?;
        let actual = format!("{:x}", Sha256::digest(&content));
        let mut identity = Sha256::new();
        identity.update([1u8]);
        identity.update(metadata.mode().to_be_bytes());
        identity.update(&content);
        if expected_identity != &format!("{:x}", identity.finalize()) {
            return Err(refused());
        }
        let after = input.metadata()?;
        if content.len() as u64 != metadata.len()
            || &actual != expected
            || after.mode() != metadata.mode()
            || after.ino() != metadata.ino()
            || after.dev() != metadata.dev()
        {
            return Err(refused());
        }
        if expected_paths.get(path).is_some_and(|expected| {
            expected != &format!("file:{:o}:{actual}", metadata.mode() & 0o777)
        }) {
            return Err(CoreError::Refused("shared_verification_snapshot_mismatch"));
        }
        bytes += content.len() as u64;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&destination, content)?;
        let mode = if metadata.mode() & 0o111 != 0 {
            0o555
        } else {
            0o444
        };
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(mode))?;
        files.insert(path.clone(), (actual, mode));
    }
    if expected_paths.iter().any(|(path, state)| {
        if files.contains_key(path) {
            return false;
        }
        let prefix = format!("{path}/");
        state != "absent"
            || manifest.contains_key(path)
            || manifest
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(entry, _)| entry.starts_with(&prefix))
    }) {
        return Err(CoreError::Refused("shared_verification_snapshot_mismatch"));
    }
    Ok(files)
}

struct Flight {
    result: watch::Sender<Option<Value>>,
    cancel: watch::Sender<bool>,
    consumers: AtomicUsize,
    id: String,
}
static FLIGHTS: OnceLock<Mutex<HashMap<String, Weak<Flight>>>> = OnceLock::new();
struct Consumer(Arc<Flight>);
impl Drop for Consumer {
    fn drop(&mut self) {
        if self.0.consumers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.cancel.send_replace(true);
        }
    }
}
fn subscribe(key: &str) -> CoreResult<(Consumer, bool)> {
    let mut map = FLIGHTS
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| refused())?;
    map.retain(|_, flight| flight.strong_count() > 0);
    if map
        .get(key)
        .and_then(Weak::upgrade)
        .is_some_and(|f| f.result.borrow().is_none() && *f.cancel.borrow())
    {
        return Err(CoreError::Refused("shared_verification_retiring"));
    }
    if let Some(flight) = map
        .get(key)
        .and_then(Weak::upgrade)
        .filter(|f| f.result.borrow().is_none() && !*f.cancel.borrow())
    {
        flight.consumers.fetch_add(1, Ordering::AcqRel);
        return Ok((Consumer(flight), false));
    }
    let (result, _) = watch::channel(None);
    let (cancel, _) = watch::channel(false);
    let flight = Arc::new(Flight {
        result,
        cancel,
        consumers: AtomicUsize::new(1),
        id: native_effects::identity()?,
    });
    map.insert(key.to_owned(), Arc::downgrade(&flight));
    Ok((Consumer(flight), true))
}
async fn execute(mut input: Inputs, spec: Spec, flight: Arc<Flight>) -> CoreResult<Value> {
    use crate::native_driver::verification;

    verification::check_shutdown()?;
    let _permit = crate::native_resources::shared_command(flight.cancel.subscribe()).await?;
    verification::check_shutdown()?;
    image_available(&spec, &input.scratch.path).await?;
    if *flight.cancel.borrow() {
        return Err(CoreError::Refused("runtime_stopped"));
    }
    // The durable daemon name prevents a second physical run after a restart.
    // A name collision is a refusal, never permission to remove another run.
    let name = format!("cortex-shared-{}", input.key);
    let cidfile = input.scratch.path.join("container-id");
    let mut command = docker(&input.scratch.path)?;
    command
        .args([
            "run",
            "--rm",
            "--pull=never",
            "--name",
            &name,
            "--cidfile",
        ])
        .arg(&cidfile)
        .args([
            "--network=none",
            "--no-healthcheck",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--pids-limit=256",
            "--memory=2g",
            "--cpus=2",
            "--stop-timeout=1",
            "--user=65534:65534",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
            "--tmpfs",
            "/work:rw,exec,nosuid,nodev,size=1g,mode=1777",
            "--mount",
        ])
        .arg(format!(
            "type=bind,source={},target=/source,readonly",
            input.snapshot.display()
        ))
        .args([
            "--workdir=/source",
            "--entrypoint=/usr/bin/env",
            &spec.image,
            "-i",
            "PATH=/opt/cargo/bin:/usr/local/bin:/usr/bin:/bin",
            "HOME=/tmp/home",
            "CARGO_HOME=/tmp/cargo",
            "RUSTUP_HOME=/opt/rustup",
            "CARGO_TARGET_DIR=/work/target",
            "LANG=C.UTF-8",
            "TZ=UTC",
            "/usr/bin/timeout",
            "--kill-after=5",
            "1200",
            "/bin/sh",
            "-c",
            "mkdir -p /tmp/home /tmp/cargo || exit; for p in registry git config config.toml; do if [ -e /opt/cargo/$p ]; then ln -s /opt/cargo/$p /tmp/cargo/$p || exit; fi; done; exec \"$@\"",
            "cortex-check",
        ])
        .args(&spec.argv);
    // Keep the private source if the daemon may still have a live mount.
    input.scratch.removable = false;
    let result = native_effects::run_container_verifier(
        command,
        PathBuf::from("/source"),
        &spec.argv,
        flight.cancel.subscribe(),
        Duration::from_secs(1210),
    )
    .await;
    if matches!(&result, Err(error) if error.code() == verification::SERVICE_STOPPED) {
        // Launch itself refused; no daemon request could have mounted this snapshot.
        input.scratch.removable = true;
        return result;
    }
    let container = match std::fs::read_to_string(&cidfile) {
        Ok(id) => id,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A failed launch can have no CID file. Observe absence by name
            // before removing the snapshot, and never remove a container by name.
            let launch_failed = result.as_ref().is_ok_and(|r| {
                r["observation"]["complete"] == true
                    && r["observation"]["output_truncated"] == false
                    && r["observation"]["exit_code"] == 125
            });
            if launch_failed {
                if let Ok((absent, _)) = container_absent(&input.scratch.path, &name).await {
                    input.scratch.removable = absent;
                }
            }
            return Err(refused());
        }
        Err(error) => return Err(error.into()),
    };
    let container = container.trim();
    if container.len() != 64
        || !container
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(refused());
    }
    // Killing the client alone does not stop a daemon-owned container.
    let mut remove = docker(&input.scratch.path)?;
    remove.args(["rm", "--force", container]);
    let (_, cancel) = watch::channel(false);
    let cleanup =
        native_effects::capture_limited(remove, Duration::from_secs(20), cancel, 4096, false)
            .await?;
    // A normal --rm run already removed it; verify absence independently.
    let (absent, missing) = container_absent(&input.scratch.path, container).await?;
    if !cleanup.complete
        || cleanup.truncated
        || !absent
        || (cleanup.code != Some(0) && String::from_utf8_lossy(&cleanup.stderr).trim() != missing)
    {
        return Err(refused());
    }
    input.scratch.removable = true;
    let mut result = result?;
    result["profile"] = json!("offline-private-container-v2");
    result["shared_verification"] = json!({"run_id":flight.id,"identity":input.key,"image":spec.image,"source_digest":input.source_digest,"cleanup_confirmed":true});
    result["source_evidence"] =
        json!({"kind":"immutable_snapshot","source_digest":input.source_digest});
    Ok(result)
}
async fn container_absent(config: &Path, identity: &str) -> CoreResult<(bool, String)> {
    let mut inspect = docker(config)?;
    inspect.args(["container", "inspect", identity]);
    let (_, cancel) = watch::channel(false);
    let observed =
        native_effects::capture_limited(inspect, Duration::from_secs(10), cancel, 4096, false)
            .await?;
    let missing = format!("Error response from daemon: No such container: {identity}");
    let absent = observed.complete
        && !observed.truncated
        && observed.code == Some(1)
        && String::from_utf8_lossy(&observed.stderr).trim() == missing;
    Ok((absent, missing))
}

#[cfg(test)]
pub(super) async fn verify(
    root: PathBuf,
    spec: Spec,
    cancel: watch::Receiver<bool>,
) -> CoreResult<Value> {
    let digest = native_effects::observe_result_checkout(root.clone())
        .await?
        .0;
    verify_bound(root, spec, Some(&digest), BTreeMap::new(), cancel).await
}

pub(super) async fn verify_bound(
    root: PathBuf,
    spec: Spec,
    expected: Option<&str>,
    expected_paths: BTreeMap<String, String>,
    mut cancel: watch::Receiver<bool>,
) -> CoreResult<Value> {
    let input = inputs_bound(root, &spec, expected_paths).await?;
    if Some(input.source_digest.as_str()) != expected {
        return Err(CoreError::Refused("shared_verification_snapshot_mismatch"));
    }
    if *cancel.borrow() {
        return Err(CoreError::Refused("stop_origin_unknown"));
    }
    use crate::native_driver::verification;

    let shutdown = verification::shutdown_fence();
    let (consumer, leader) = {
        let _admitted = verification::admit_launch(shutdown.as_ref())?;
        subscribe(&input.key)?
    };
    if leader {
        let flight = consumer.0.clone();
        tokio::spawn(async move {
            let result = verification::with_shutdown(
                shutdown,
                execute(input, spec, flight.clone()),
            )
            .await
            .unwrap_or_else(
                |e| json!({"observation":{"complete":false,"exit_code":null,"failure":e.code()}}),
            );
            flight.result.send_replace(Some(result));
        });
    }
    let mut result = consumer.0.result.subscribe();
    loop {
        if *cancel.borrow() {
            return Err(CoreError::Refused("stop_origin_unknown"));
        }
        if let Some(value) = result.borrow().clone() {
            return Ok(value);
        }
        tokio::select! {
            changed = result.changed() => { changed.map_err(|_| refused())?; },
            changed = cancel.changed() => { if changed.is_err() { return Err(CoreError::Refused("stop_origin_unknown")); } }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stale_source_is_refused_before_any_container_launch() {
        let project = Scratch::fixture().unwrap();
        std::fs::write(project.path.join("lib.rs"), "fn fixture() {}").unwrap();
        let spec = Spec {
            image: format!("sha256:{}", "a".repeat(64)),
            argv: [
                "cargo",
                "test",
                "--locked",
                "--offline",
                "-p",
                "fixture",
                "--lib",
            ]
            .map(str::to_owned)
            .to_vec(),
        };
        let (_stop, cancel) = watch::channel(false);
        let refused = verify_bound(
            project.path.clone(),
            spec.clone(),
            Some("different source"),
            BTreeMap::new(),
            cancel.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code(), "shared_verification_snapshot_mismatch");
        // Even a matching checkout digest cannot authorize a snapshot containing
        // different reviewed bytes.
        let digest = native_effects::observe_result_checkout(project.path.clone())
            .await
            .unwrap()
            .0;
        let expected = BTreeMap::from([("lib.rs".to_owned(), "absent".to_owned())]);
        let refused = verify_bound(project.path.clone(), spec, Some(&digest), expected, cancel)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), "shared_verification_snapshot_mismatch");
    }

    #[test]
    fn image_identity_is_not_a_tag_or_remote_reference() {
        assert!(valid_image(&format!("sha256:{}", "a".repeat(64))));
        for image in [
            "ubuntu:latest",
            "sha256:abc",
            "tcp://host:2375",
            "sha256:ZZ",
        ] {
            assert!(!valid_image(image));
        }
    }
    #[test]
    fn model_image_and_arbitrary_commands_cannot_enable_the_daemon() {
        let a = format!("sha256:{}", "a".repeat(64));
        let image = if std::env::var(IMAGE_ENV).ok().as_deref() == Some(&a) {
            format!("sha256:{}", "b".repeat(64))
        } else {
            a
        };
        let argv = vec![
            PREFIX.into(),
            image,
            "--".into(),
            "cargo".into(),
            "test".into(),
            "--locked".into(),
            "--offline".into(),
            "-p".into(),
            "fixture".into(),
            "--lib".into(),
        ];
        assert!(selection(&argv).is_err());
        let mut arbitrary = argv;
        arbitrary[3] = "/bin/sh".into();
        assert!(selection(&arbitrary).is_err());
        assert!(selection(&["docker".into(), "run".into()])
            .unwrap()
            .is_none());
    }
    #[test]
    fn sharing_is_inflight_only_and_cancellation_counts_consumers() {
        let key = native_effects::identity().unwrap();
        let (one, lead) = subscribe(&key).unwrap();
        assert!(lead);
        let (two, lead) = subscribe(&key).unwrap();
        assert!(!lead);
        assert!(Arc::ptr_eq(&one.0, &two.0));
        drop(one);
        assert!(!*two.0.cancel.borrow());
        let flight = two.0.clone();
        drop(two);
        assert!(*flight.cancel.borrow());
        assert!(subscribe(&key).is_err());
        flight
            .result
            .send_replace(Some(json!({"observation":{"complete":false}})));
        let (next, lead) = subscribe(&key).unwrap();
        assert!(lead);
        assert!(!Arc::ptr_eq(&flight, &next.0));
        next.0
            .result
            .send_replace(Some(json!({"observation":{"exit_code":1}})));
        let (third, lead) = subscribe(&key).unwrap();
        assert!(lead);
        assert!(!Arc::ptr_eq(&next.0, &third.0));
    }
    #[test]
    fn failures_are_shared_without_becoming_passes() {
        let key = native_effects::identity().unwrap();
        let (one, _) = subscribe(&key).unwrap();
        let (two, _) = subscribe(&key).unwrap();
        one.0.result.send_replace(Some(
            json!({"observation":{"complete":true,"exit_code":101}}),
        ));
        assert_eq!(
            two.0.result.borrow().as_ref().unwrap()["observation"]["exit_code"],
            101
        );
    }

    #[tokio::test]
    async fn private_snapshot_rejects_symlinks_and_binds_exact_bytes() {
        let project = Scratch::fixture().unwrap();
        std::fs::write(project.path.join("source"), "reviewed bytes").unwrap();
        let spec = Spec {
            image: format!("sha256:{}", "a".repeat(64)),
            argv: vec!["cargo".into(), "test".into()],
        };
        let first = inputs(project.path.clone(), &spec).await.unwrap();
        assert_eq!(
            std::fs::read(first.snapshot.join("source")).unwrap(),
            b"reviewed bytes"
        );
        std::fs::write(project.path.join("source"), "different bytes").unwrap();
        let second = inputs(project.path.clone(), &spec).await.unwrap();
        assert_ne!(first.key, second.key);
        std::os::unix::fs::symlink("source", project.path.join("link")).unwrap();
        assert!(inputs(project.path.clone(), &spec).await.is_err());
    }

    #[tokio::test]
    async fn private_snapshot_keeps_tracked_dependencies_outside_review() {
        let project = Scratch::fixture().unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("/usr/bin/git")
                .current_dir(&project.path)
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        let dependency = project.path.join("dependency.rs");
        std::fs::write(project.path.join("consumer.rs"), "mod dependency;").unwrap();
        std::fs::write(&dependency, "const INPUT: u8 = 1;").unwrap();
        git(&["init", "-q"]);
        git(&["add", "--", "consumer.rs", "dependency.rs"]);
        let spec = Spec {
            image: format!("sha256:{}", "a".repeat(64)),
            argv: vec!["cargo".into(), "test".into()],
        };
        for restore in [true, false] {
            let input = inputs(project.path.clone(), &spec).await.unwrap();
            let private_dependency = input.snapshot.join("dependency.rs");
            std::fs::write(&dependency, "const INPUT: u8 = 2;").unwrap();
            assert_eq!(
                std::fs::read_to_string(&private_dependency).unwrap(),
                "const INPUT: u8 = 1;"
            );
            if restore {
                std::fs::write(&dependency, "const INPUT: u8 = 1;").unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(&private_dependency).unwrap(),
                "const INPUT: u8 = 1;"
            );
            let live_digest = native_effects::observe_digest(project.path.clone())
                .await
                .unwrap();
            assert_eq!(live_digest == input.source_digest, restore);
            let scratch = input.scratch.path.clone();
            drop(input);
            assert!(!scratch.exists());
        }
    }

    /// Explicit local Docker qualification, never silently skipped or treated as
    /// default coverage. The service-start image setting must name an installed
    /// image with Cargo/Rust at /opt/cargo and /opt/rustup and GNU coreutils.
    #[tokio::test]
    #[ignore = "requires owner-configured local Docker image; see shared-verification.md"]
    async fn real_docker_shares_one_offline_test_and_detaches_a_cancelled_consumer() {
        let image = std::env::var(IMAGE_ENV).expect("owner-configured image is required");
        let argv = vec![
            PREFIX.into(),
            image,
            "--".into(),
            "cargo".into(),
            "test".into(),
            "--locked".into(),
            "--offline".into(),
            "-p".into(),
            "shared-fixture".into(),
            "--lib".into(),
        ];
        let spec = selection(&argv).unwrap().unwrap();
        let project = Scratch::fixture().unwrap();
        std::fs::write(project.path.join("Cargo.toml"), "[package]\nname=\"shared-fixture\"\nversion=\"0.1.0\"\nedition=\"2024\"\n[lib]\npath=\"lib.rs\"\n").unwrap();
        std::fs::write(
            project.path.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"shared-fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let host_only = Scratch::fixture().unwrap();
        let sentinel = host_only.path.join("unmounted-host-file");
        std::fs::write(&sentinel, "private host sentinel").unwrap();
        std::fs::write(
            project.path.join("dependency.rs"),
            "pub const INPUT: u8 = 1;",
        )
        .unwrap();
        std::fs::write(project.path.join("lib.rs"), format!("mod dependency; #[test] fn shared() {{ assert_eq!(dependency::INPUT, 1); assert!(std::fs::write(\"/source/dependency.rs\", b\"unexpected mutation\").is_err()); std::thread::sleep(std::time::Duration::from_secs(2)); assert!(!std::path::Path::new(\"/var/run/docker.sock\").exists()); assert!(!std::path::Path::new({:?}).exists()); assert_eq!(std::env::var(\"HOME\").unwrap(), \"/tmp/home\"); }}\n", sentinel.to_str().unwrap())).unwrap();
        let (_one, a) = watch::channel(false);
        let (_two, b) = watch::channel(false);
        let (stop, c) = watch::channel(false);
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            stop.send_replace(true);
        };
        let (one, two, three, ()) = tokio::join!(
            verify(project.path.clone(), spec.clone(), a),
            verify(project.path.clone(), spec.clone(), b),
            verify(project.path.clone(), spec, c),
            cancel
        );
        let one = one.unwrap();
        let two = two.unwrap();
        assert_eq!(one["observation"]["exit_code"], 0, "{one}");
        assert_eq!(one["source_evidence"]["kind"], "immutable_snapshot");
        assert_eq!(
            one["shared_verification"]["run_id"],
            two["shared_verification"]["run_id"]
        );
        assert!(one["shared_verification"]["run_id"].is_string());
        assert_eq!(three.unwrap_err().code(), "stop_origin_unknown");

        // Exercise the real task driver as well: its project-wide scheduling
        // mutex must not serialize independent tasks before they can subscribe.
        let key =
            cortex_core::ProjectKey::new(&project.path, cortex_core::StoreChannel::Dev).unwrap();
        let host =
            tokio::task::spawn_blocking(move || crate::native_sessions::NativeHost::open(key))
                .await
                .unwrap()
                .unwrap();
        let owner_one = host
            .create("shared-one".into(), "Check fixture".into(), "owner".into())
            .await
            .unwrap();
        let owner_two = host
            .create("shared-two".into(), "Check fixture".into(), "owner".into())
            .await
            .unwrap();
        let snapshot = native_effects::observe(project.path.clone()).await.unwrap();
        let digest = snapshot.project_digest.unwrap();
        let plan = json!({"tasks":[],"verification":[argv]});
        host.executor
            .write(move |db| {
                for task in ["shared-one", "shared-two"] {
                    db.execute(
                        "UPDATE runtime_tasks SET state='VERIFYING',plan_json=? WHERE task_id=?",
                        (plan.to_string(), task),
                    )?;
                    let revision: i64 = db.query_row(
                        "SELECT revision FROM runtime_tasks WHERE task_id=?",
                        [task],
                        |r| r.get(0),
                    )?;
                    cortex_core::lifecycle::event_tx(
                        db,
                        task,
                        "REVIEW_NOT_REQUIRED",
                        json!({"revision":revision,"revision_digest":digest}),
                    )?;
                }
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let (one, two) = tokio::join!(
            host.advance_step("shared-one".into(), owner_one, true),
            host.advance_step("shared-two".into(), owner_two, true)
        );
        assert_eq!(one.unwrap()["recheck"], true);
        assert_eq!(two.unwrap()["recheck"], true);
        host.executor.read(|db| {
            let mut query=db.prepare("SELECT task_id,result_json FROM runtime_requests WHERE actor='native-verifier-output' AND operation='native_command_output' ORDER BY task_id")?;
            let rows=query.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<Result<Vec<_>,_>>()?;
            assert_eq!(rows.len(),2);
            let first:Value=serde_json::from_str(&rows[0].1)?; let second:Value=serde_json::from_str(&rows[1].1)?;
            assert_eq!(first["observation"]["exit_code"],0,"{first}");
            assert_eq!(second["observation"]["exit_code"],0,"{second}");
            assert_eq!(first["shared_verification"]["run_id"],second["shared_verification"]["run_id"]);
            assert!(first["shared_verification"]["run_id"].is_string());
            assert_ne!(first["tool_call_ref"],second["tool_call_ref"]);
            Ok(())
        }).unwrap().await.unwrap().unwrap();
        tokio::task::spawn_blocking(move || drop(host))
            .await
            .unwrap();
    }
}
