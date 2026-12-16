//! Run an audited single-file predicate on the exact bytes observed at preflight.
use crate::{
    native_command_live::{command_path, policy::cleanup_scratch, Profile, Sandbox},
    native_effects, native_sandbox,
};
use cortex_core::{scheduler::policy::scoped_verification_file, CoreError, CoreResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio::sync::watch;

fn unavailable() -> CoreError {
    CoreError::Refused("verification_snapshot_unavailable")
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = cleanup_scratch(&self.0);
    }
}

fn copy_input(root: &Path, path: &str, expected: &str, cwd: &Path) -> CoreResult<()> {
    const LIMIT: u64 = 256 << 20;
    let directory = crate::native_project::open_project_root(root)?;
    let mut source = native_effects::open_snapshot_path(&directory, path)?;
    let metadata = source.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > LIMIT {
        return Err(unavailable());
    }
    let destination = cwd.join(path);
    fs::create_dir_all(destination.parent().ok_or_else(unavailable)?)?;
    let mut output = fs::File::create_new(&destination)?;
    let mut reader = (&mut source).take(metadata.len() + 1);
    let mut hash = Sha256::new();
    let mut count = 0u64;
    let mut buffer = [0; 65536];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        hash.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    let after = source.metadata()?;
    if after.nlink() != 1
        || after.mode() != metadata.mode()
        || (after.ctime(), after.ctime_nsec()) != (metadata.ctime(), metadata.ctime_nsec())
    {
        return Err(unavailable());
    }
    let state = format!("file:{:o}:{:x}", metadata.mode() & 0o777, hash.finalize());
    if count != metadata.len() || state != expected {
        return Err(unavailable());
    }
    fs::set_permissions(destination, fs::Permissions::from_mode(0o444))?;
    Ok(())
}

fn system_program(
    root: &Path,
    program: &str,
    env: &BTreeMap<OsString, OsString>,
) -> CoreResult<PathBuf> {
    let name = Path::new(program).file_name().ok_or_else(unavailable)?;
    let system = Path::new("/usr/bin").join(name);
    if !Path::new(program).is_absolute() {
        let search = command_path(root, env).ok_or_else(unavailable)?;
        let first = std::env::split_paths(&search)
            .map(|p| p.join(name))
            .find(|p| {
                p.metadata()
                    .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
            })
            .ok_or_else(unavailable)?;
        if first.canonicalize()? != system.canonicalize()? {
            return Err(unavailable());
        }
    }
    Ok(system)
}

/// File copying must respect every private tree hidden from read-only commands.
fn permitted_inputs(
    root: &Path,
    paths: &[&str],
    env: &BTreeMap<OsString, OsString>,
) -> CoreResult<()> {
    let home = env.get(OsStr::new("HOME")).map(Path::new);
    if home.is_some_and(|p| p.canonicalize().ok().as_deref() == Some(root)) {
        return Err(unavailable());
    }
    let private: Vec<_> = native_sandbox::secrets(home, env)
        .into_iter()
        .chain(crate::native_store_policy::roots(env)?)
        .chain(native_sandbox::indexed_project_secrets(root)?)
        .collect();
    for path in paths {
        let full = root.join(path);
        if Path::new(path)
            .components()
            .any(|c| native_sandbox::secret_name(c.as_os_str()))
            || private.iter().any(|entry| full.starts_with(entry))
        {
            return Err(unavailable());
        }
    }
    Ok(())
}

/// Check the ordinary verifier's sources and program resolution before selecting
/// a narrow reservation. A project wrapper can run under a full reservation.
pub(super) async fn available(root: PathBuf, commands: &[Vec<String>]) -> bool {
    let commands = commands.to_owned();
    tokio::task::spawn_blocking(move || {
        let env = crate::tool_path::environment();
        let paths: Option<Vec<_>> = commands
            .iter()
            .map(|a| scoped_verification_file(a))
            .collect();
        let programs: std::collections::BTreeSet<_> =
            commands.iter().filter_map(|a| a.first()).collect();
        paths.is_some_and(|paths| permitted_inputs(&root, &paths, &env).is_ok())
            && programs
                .iter()
                .all(|program| system_program(&root, program, &env).is_ok())
    })
    .await
    .unwrap_or(false)
}

pub(crate) async fn verify(
    root: &Path,
    argv: &[String],
    inputs: &BTreeMap<String, String>,
    cancel: watch::Receiver<bool>,
) -> CoreResult<Value> {
    let path = scoped_verification_file(argv)
        .ok_or_else(unavailable)?
        .to_owned();
    let expected = inputs.get(&path).ok_or_else(unavailable)?.clone();
    let project = root.to_owned();
    let arguments = argv.to_owned();
    let source = json!({ (path.clone()): expected });
    let (scratch, cwd, sandbox, program) = tokio::task::spawn_blocking(move || {
        let env = crate::tool_path::environment();
        permitted_inputs(&project, &[&path], &env)?;
        let program = system_program(&project, &arguments[0], &env)?;
        let scratch = Scratch(cortex_core::project_tmp::scratch(&project, "verify-file")?);
        let cwd = scratch.0.join("source");
        fs::create_dir(&cwd)?;
        copy_input(&project, &path, &expected, &cwd)?;
        let sandbox = Sandbox::with_environment(&project, Profile::ReadOnly, &[], &[], false, env)?;
        Ok::<_, CoreError>((scratch, cwd, sandbox, program))
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    let mut actual = argv.to_owned();
    actual[0] = program.to_str().ok_or_else(unavailable)?.into();
    let mut command = sandbox.command_at(&actual, Some(&cwd))?;
    // Only the pinned program and the literal argv determine the predicate.
    command.env_clear().env("LC_ALL", "C");
    let mut receipt = native_effects::run_verifier(
        command.into(),
        root.to_owned(),
        argv,
        cancel,
        native_effects::VERIFICATION_DEADLINE,
    )
    .await?;
    let cleaned = cleanup_scratch(&scratch.0).is_ok();
    receipt["source_evidence"] = json!({
        "kind":"isolated_file_copy","inputs":source,"execution_cwd":cwd,
        "executable":program,"cleanup_confirmed":cleaned
    });
    if !cleaned || receipt["observation"]["output_truncated"] != false {
        receipt["observation"]["complete"] = json!(false);
        receipt["observation"]["failure"] = json!("verification_snapshot_unavailable");
    }
    Ok(receipt)
}
