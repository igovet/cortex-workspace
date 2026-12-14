//! Build npm's conventional dist directory without opening the real checkout for writes.
use crate::{
    native_command_live::{Profile, Sandbox},
    native_effects,
    native_shared_verification::copy_source,
};
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::os::unix::fs::MetadataExt;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, sync::watch};

pub(super) const UNAVAILABLE: &str = "verification_snapshot_unavailable";

fn prefix(argv: &[String]) -> Option<&Path> {
    let path = match argv {
        [npm, run, build] if npm == "npm" && run == "run" && build == "build" => Path::new(""),
        [npm, prefix, directory, run, build]
            if npm == "npm"
                && prefix == "--prefix"
                && run == "run"
                && build == "build"
                && !directory.is_empty() =>
        {
            Path::new(directory)
        }
        _ => return None,
    };
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
        .then_some(path)
}

/// Only retry a complete compiler result whose emit failures are all in this
/// package's conventional output directory.
fn denied_dist<'a>(root: &Path, argv: &'a [String], observation: &Value) -> Option<&'a Path> {
    let package = prefix(argv)?;
    if cortex_core::lifecycle::completion::verifier_environment(observation, false)
        != Some("verification_output_write_denied")
    {
        return None;
    }
    let output = root.join(package).join("dist");
    for line in ["stderr", "stdout"]
        .into_iter()
        .filter_map(|field| observation[field].as_str())
        .flat_map(str::lines)
        .filter(|line| line.contains("error TS5033:"))
    {
        let path = Path::new(
            line.split_once("Could not write file '")?
                .1
                .split_once("'")?
                .0,
        );
        let relative = path.strip_prefix(&output).ok()?;
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            return None;
        }
    }
    Some(package)
}

struct Snapshot(PathBuf);

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = crate::native_command_live::policy::cleanup_scratch(&self.0);
    }
}

fn unavailable() -> CoreError {
    CoreError::Refused(UNAVAILABLE)
}

struct DependencyDirectory {
    relative: PathBuf,
    device: u64,
    inode: u64,
}

impl DependencyDirectory {
    fn still_at(&self, root: &Path) -> bool {
        let path = root.join(&self.relative);
        path.canonicalize().is_ok_and(|resolved| resolved == path)
            && path
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && m.dev() == self.device && m.ino() == self.inode)
    }
}

// npm searches the package and its ancestors. Retain the same locations for
// installed dependencies. Landlock grants no writes to these live directories.
fn link_dependencies(
    root: &Path,
    snapshot: &Path,
    package: &Path,
) -> CoreResult<Vec<DependencyDirectory>> {
    let mut links = Vec::new();
    for ancestor in package.ancestors() {
        let relative = ancestor.join("node_modules");
        let dependency = root.join(&relative);
        let destination = snapshot.join(&relative);
        let metadata = match dependency.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() && dependency.canonicalize()? == dependency => {
                metadata
            }
            Ok(_) => return Err(unavailable()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !destination.exists() {
            std::os::unix::fs::symlink(&dependency, &destination)?;
            links.push(DependencyDirectory {
                relative,
                device: metadata.dev(),
                inode: metadata.ino(),
            });
        }
    }
    Ok(links)
}

pub(super) async fn retry_denied_dist(
    root: PathBuf,
    logical: Option<PathBuf>,
    argv: &[String],
    live: Value,
    expected: Option<&str>,
    cancel: watch::Receiver<bool>,
    environment: Option<BTreeMap<OsString, OsString>>,
    deadline: Duration,
) -> Value {
    if live["argv"] != json!(argv) || live["cwd"] != json!(root) {
        return live;
    }
    let Some(package) = denied_dist(&root, argv, &live["observation"]) else {
        return live;
    };
    if *cancel.borrow() {
        return live;
    }
    let retry = verify(
        root.clone(),
        logical,
        argv,
        package,
        expected,
        cancel,
        environment.unwrap_or_else(crate::tool_path::environment),
        deadline,
    )
    .await;
    let mut isolated = retry.unwrap_or_else(|error| {
        json!({"argv":argv,"cwd":root,"profile":"native-readonly-landlock",
            "observation":{"complete":false,"exit_code":null,"failure":error.code()}})
    });
    if cortex_core::lifecycle::completion::verifier_environment(&isolated["observation"], false)
        .is_some()
    {
        isolated["isolation_diagnostic"] = json!({
            "failure":isolated["observation"]["failure"],
            "exit_code":isolated["observation"]["exit_code"],
            "complete":isolated["observation"]["complete"],
        });
        isolated["observation"]["complete"] = json!(false);
        isolated["observation"]["failure"] = json!(UNAVAILABLE);
    }
    isolated["initial_live_verification"] = live;
    isolated
}

async fn verify(
    root: PathBuf,
    logical: Option<PathBuf>,
    argv: &[String],
    package: &Path,
    expected: Option<&str>,
    cancel: watch::Receiver<bool>,
    environment: BTreeMap<OsString, OsString>,
    deadline: Duration,
) -> CoreResult<Value> {
    let expected = expected.ok_or_else(unavailable)?;
    let (observed, manifest, raw) = native_effects::observe_review_manifest(root.clone())
        .await
        .map_err(|_| unavailable())?;
    if observed.project_digest.as_deref() != Some(expected) {
        return Err(unavailable());
    }
    let manifest = manifest.ok_or_else(unavailable)?;
    let project = root.clone();
    let package = package.to_owned();
    let (snapshot, cwd, dependencies, sandbox) = tokio::task::spawn_blocking(move || {
        let project = project.canonicalize()?;
        // Never treat the owner's home itself as a snapshot source.
        if environment
            .get(std::ffi::OsStr::new("HOME"))
            .and_then(|path| Path::new(path).canonicalize().ok())
            .is_some_and(|home| home == project)
        {
            return Err(unavailable());
        }
        let snapshot = Snapshot(cortex_core::project_tmp::scratch(&project, "verify-npm")?);
        let cwd = snapshot.0.join("source");
        fs::create_dir(&cwd)?;
        copy_source(&project, &cwd, &manifest, &raw, &BTreeMap::new())?;
        if !cwd.join(&package).join("package.json").is_file() {
            return Err(unavailable());
        }
        let dependencies = link_dependencies(&project, &cwd, &package)?;
        let output = cwd.join(&package).join("dist");
        // Refuse to open any witnessed source directory or file for writes.
        fs::create_dir(&output)?;
        let sandbox = match logical {
            Some(logical) => Sandbox::prepare_worktree_with_environment(
                &project,
                &logical,
                &[output],
                &[],
                environment,
            )?,
            None => Sandbox::with_environment(
                &project,
                Profile::ReadOnly,
                &[output],
                &[],
                false,
                environment,
            )?,
        };
        Ok::<_, CoreError>((snapshot, cwd, dependencies, sandbox))
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    if native_effects::observe_result_checkout(root.clone())
        .await
        .map_or(true, |(digest, _)| digest != expected)
    {
        return Err(unavailable());
    }
    if !dependencies
        .iter()
        .all(|directory| directory.still_at(&root))
    {
        return Err(unavailable());
    }
    if *cancel.borrow() {
        return Err(CoreError::Refused("stop_origin_unknown"));
    }
    let mut command = Command::from(sandbox.command_at(argv, Some(&cwd))?);
    command.env("npm_config_cache", sandbox.scratch().join("npm-cache"));
    let mut receipt =
        native_effects::run_verifier(command, root.clone(), argv, cancel, deadline).await?;
    let after = native_effects::observe_result_checkout(root.clone())
        .await
        .ok()
        .map(|(digest, _)| digest);
    let cleaned = crate::native_command_live::policy::cleanup_scratch(&snapshot.0).is_ok();
    let dependencies_stable = dependencies
        .iter()
        .all(|directory| directory.still_at(&root));
    if after.as_deref() != Some(expected) || !cleaned || !dependencies_stable {
        receipt["observation"]["complete"] = json!(false);
        receipt["observation"]["failure"] = json!(UNAVAILABLE);
    }
    receipt["source_evidence"] = json!({
        "kind":"npm_source_snapshot",
        "source_digest":expected,
        "execution_cwd":cwd,
        "after_checkout_digest":after,
        "installed_dependency_paths":dependencies.iter().map(|directory| &directory.relative).collect::<Vec<_>>(),
        "dependency_directories_stable":dependencies_stable,
        "dependency_contents":"ambient",
        "cleanup_confirmed":cleaned,
    });
    Ok(receipt)
}
