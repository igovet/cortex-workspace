//! The one run of a failed plan-supplied verification command against the task's base
//! revision: a command that fails identically there fails before any change of the task,
//! so the verifier is broken, not the product.
use super::verification::{self, VerificationIntent};
use super::*;
use cortex_core::lifecycle::verification_repair as repair;

/// A private directory below the project's scratch, removed when the check ends.
struct Scratch(std::path::PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What the base run showed: a comparison verdict, its signature and a small receipt
/// summary, or the reason an exact base run was not possible.
enum Base {
    Ran(Value),
    NotChecked(&'static str),
}

impl NativeHost {
    /// Runs `argv` once against the task's recorded base commit when it just failed as a
    /// product or test failure and was not checked before in the task, and records the
    /// outcome (`VERIFIER_BASE_CHECKED`, and `VERIFIER_BROKEN` when the failure is the
    /// same). A task without a recorded base (no worktree checkout), a command the
    /// runtime cannot run elsewhere, or a base run that could not start is recorded as
    /// not checked: nothing is inferred and the normal repair route applies.
    pub(super) async fn check_verifier_base(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        intent: &std::sync::Arc<VerificationIntent>,
        checkout: &cortex_core::workspace::worktrees::ExecutionCheckout,
        revision: i64,
        argv: &[String],
        observation: &Value,
    ) -> CoreResult<()> {
        if !matches!(
            repair::classify(observation),
            Some("product" | "test_failure")
        ) {
            return Ok(());
        }
        let (t, a) = (task.to_owned(), json!(argv));
        if recv(
            self.executor
                .read(move |db| repair::base_checked(db, &t, &a))?,
        )
        .await?
        {
            return Ok(());
        }
        let base = checkout.worktree.as_ref().map(|w| w.base_sha.clone());
        let outcome = match &base {
            None => Base::NotChecked("no_recorded_base"),
            Some(base) => match self
                .run_on_base(task, owner, intent, checkout, base, argv, observation)
                .await
            {
                Ok(outcome) => outcome,
                Err(error) if error.code() == verification::SERVICE_STOPPED => return Err(error),
                Err(error) => Base::NotChecked(error.code()),
            },
        };
        let (verdict, reason, signature, receipt) = match outcome {
            Base::Ran(result) => (
                result["verdict"]
                    .as_str()
                    .unwrap_or("inconclusive")
                    .to_owned(),
                None,
                serde_json::from_value::<Vec<String>>(result["signature"].clone())
                    .unwrap_or_default(),
                Some(result["receipt"].clone()),
            ),
            Base::NotChecked(reason) => ("not_checked".to_owned(), Some(reason), Vec::new(), None),
        };
        let (t, o, a, checking) = (task.to_owned(), owner.clone(), json!(argv), intent.clone());
        recv(self.executor.write(move |db| {
            checking.check(db, &t, &o)?;
            repair::record_base_check_tx(
                db,
                &t,
                revision,
                &a,
                base.as_deref(),
                &verdict,
                reason,
                &signature,
                receipt.as_ref(),
            )
        })?)
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_on_base(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        intent: &std::sync::Arc<VerificationIntent>,
        checkout: &cortex_core::workspace::worktrees::ExecutionCheckout,
        base: &str,
        argv: &[String],
        observation: &Value,
    ) -> CoreResult<Base> {
        if !matches!(base.len(), 40 | 64) || !base.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Ok(Base::NotChecked("base_unrecorded"));
        }
        // A command bound to an immutable snapshot of the live checkout cannot run on
        // another tree.
        if crate::native_shared_verification::selection(argv)?.is_some() {
            return Ok(Base::NotChecked("shared_verification_not_replayable"));
        }
        let source = checkout.path().to_owned();
        let logical = self.root.clone();
        let base_commit = base.to_owned();
        let (scratch, tree) = tokio::task::spawn_blocking(move || {
            let scratch = Scratch(cortex_core::project_tmp::scratch(&logical, "verify-base")?);
            let tree = scratch.0.join("base");
            std::fs::create_dir(&tree)?;
            export_commit(&source, &base_commit, &tree)?;
            Ok::<_, std::io::Error>((scratch, tree))
        })
        .await
        .map_err(|_| CoreError::Refused("native_host_closed"))?
        .map_err(|_| CoreError::Refused("base_export_unavailable"))?;
        let (t, o, checking) = (task.to_owned(), owner.clone(), intent.clone());
        let permit = crate::native_resources::admit_mode(
            &self.executor,
            task,
            None,
            owner.epoch,
            crate::native_resources::Work::command(argv),
            false,
            || async {
                verification::check_shutdown()?;
                let (t, o, checking) = (t.clone(), o.clone(), checking.clone());
                recv(self.executor.read(move |db| checking.check(db, &t, &o))?).await
            },
        )
        .await?;
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let receipt = match crate::native_cargo::selection(argv) {
            Some(selection) => {
                native_effects::verify_cargo(
                    tree.clone(),
                    None,
                    argv,
                    &selection,
                    crate::native_cargo::Mode::Rebuild,
                    receiver,
                )
                .await
            }
            None => native_effects::verify_cancelled(tree.clone(), argv, receiver).await,
        };
        drop(permit);
        let receipt = receipt?;
        if receipt["observation"]["exit_code"].is_null() {
            verification::check_shutdown()?;
        }
        let roots = |path: &std::path::Path| {
            let mut roots = vec![path.to_string_lossy().into_owned()];
            roots.extend(
                path.canonicalize()
                    .map(|p| p.to_string_lossy().into_owned()),
            );
            roots
        };
        let (verdict, signature) = repair::base_verdict(
            observation,
            &roots(checkout.path()),
            &receipt["observation"],
            &roots(&tree),
        );
        drop(scratch);
        Ok(Base::Ran(json!({
            "verdict":verdict,"signature":signature,
            "receipt":{"exit_code":receipt["observation"]["exit_code"],
                "complete":receipt["observation"]["complete"],
                "scenarios":signature}
        })))
    }
}

/// Exports the tracked files of `commit` into the empty directory `into`, from the Git
/// checkout at `repository`: no worktree is registered and no ignored file comes along.
fn export_commit(
    repository: &std::path::Path,
    commit: &str,
    into: &std::path::Path,
) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let clean = |command: &mut Command| {
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0");
    };
    let mut archive = Command::new("/usr/bin/git");
    archive
        .args(["-c", "core.hooksPath=/dev/null", "-C"])
        .arg(repository)
        .args(["archive", "--format=tar", commit])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    clean(&mut archive);
    let mut archive = archive.spawn()?;
    let mut extract = Command::new("/usr/bin/tar");
    extract
        .args(["-x", "--no-same-owner", "-C"])
        .arg(into)
        .stdin(
            archive
                .stdout
                .take()
                .ok_or(std::io::ErrorKind::BrokenPipe)?,
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    clean(&mut extract);
    let extracted = extract.status()?;
    let archived = archive.wait()?;
    if extracted.success() && archived.success() {
        Ok(())
    } else {
        Err(std::io::ErrorKind::Other.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::DirBuilderExt, path::PathBuf, process::Command};

    struct Fixture {
        root: PathBuf,
        checkout: Option<PathBuf>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(checkout) = &self.checkout {
                let _ = Command::new("/usr/bin/git")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .current_dir(self.root.join("project"))
                    .args(["worktree", "remove", "--force"])
                    .arg(checkout)
                    .output();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn git(project: &std::path::Path, args: &[&str]) {
        assert!(Command::new("/usr/bin/git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Cortex Test")
            .env("GIT_AUTHOR_EMAIL", "cortex@example.test")
            .env("GIT_COMMITTER_NAME", "Cortex Test")
            .env("GIT_COMMITTER_EMAIL", "cortex@example.test")
            .current_dir(project)
            .args(args)
            .status()
            .unwrap()
            .success());
    }

    /// A command committed in the project that fails the same way before and after any
    /// change of the task is a broken verifier: its failure on the base is recorded once
    /// (`VERIFIER_BASE_CHECKED`, `VERIFIER_BROKEN`) and the private base copy is removed.
    #[tokio::test]
    async fn a_command_failing_identically_on_the_base_commit_is_recorded_as_a_broken_verifier() {
        let mut fixture = Fixture {
            root: std::env::temp_dir().join(format!(
                "cortex-verifier-base-{}",
                native_effects::identity().unwrap()
            )),
            checkout: None,
        };
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.root)
            .unwrap();
        let project = fixture.root.join("project");
        let worktrees = fixture.root.join("worktrees");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&worktrees).unwrap();
        std::fs::write(project.join(".gitignore"), "/.tmp/\n").unwrap();
        std::fs::write(
            project.join("verify-fixture"),
            "echo 'test a::b ... FAILED'\necho \"thread 'a::b' (1) panicked at src/a.rs:1:1:\"\necho 'assertion failed: left == right'\nexit 101\n",
        )
        .unwrap();
        git(&project, &["init", "-q"]);
        git(&project, &["add", ".gitignore", "verify-fixture"]);
        git(&project, &["commit", "-qm", "Fixture"]);
        let key = cortex_core::ProjectKey::new(&project, cortex_core::StoreChannel::Dev).unwrap();
        let host = tokio::task::spawn_blocking(move || NativeHost::open(key))
            .await
            .unwrap()
            .unwrap();
        let started = host
            .executor
            .publication(move |store| {
                store.write(|db| {
                    db.execute(
                        "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
                        [store.key().checkout_root().to_str().unwrap()],
                    )?;
                    Ok(())
                })?;
                let protocol = json!({"major":1,"minor":8});
                let draft = cortex_core::workspace::create_draft(store, "p", "owner", &json!({
                    "protocol":protocol,"projectId":"p","actorId":"owner","operation":"tasks.create",
                    "requestId":"create-a","target":"p","expectedVersion":"0","ownerEpoch":null,
                    "payload":{"description":"Verifier base fixture","checkout":{"kind":"worktree"}}
                }))?
                .receipt;
                cortex_core::workspace::start_native_worktree(store, "p", "owner", &json!({
                    "protocol":protocol,"projectId":"p","actorId":"owner","operation":"tasks.start",
                    "requestId":"start-a","target":draft["target"],"expectedVersion":"1",
                    "ownerEpoch":null,"payload":{}
                }), &worktrees)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let task = started["task"].as_str().unwrap().to_owned();
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: started["owner"]["epoch"].as_i64().unwrap(),
        };
        let checkout = host.execution_checkout(&task, &owner).await.unwrap();
        fixture.checkout = Some(checkout.path().to_owned());
        let digest = native_effects::observe(checkout.path().to_owned())
            .await
            .unwrap()
            .project_digest
            .unwrap();
        let evidence = checkout.evidence(owner.epoch).unwrap();
        let command = json!(["/bin/sh", "verify-fixture"]);
        let (t, c) = (task.clone(), command.clone());
        let revision = recv(host.executor.write(move |db| {
            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING',plan_json=? WHERE task_id=?",
                (json!({"tasks":[],"verification":[c]}).to_string(), &t),
            )?;
            let revision = domain::task_tx(db, &t)?.1;
            lifecycle::event_tx(db, &t, "REVIEW_NOT_REQUIRED",
                json!({"revision":revision,"revision_digest":digest,"checkout":evidence["checkout"],"cwd":evidence["cwd"]}))?;
            Ok(revision)
        }).unwrap()).await.unwrap();
        host.verify_plan(&task, &owner, revision).await.unwrap();
        let (t, scratch) = (task.clone(), project.join(".tmp"));
        let events = recv(host.executor.read(move |db| {
            let events = |kind: &str| -> CoreResult<Vec<Value>> {
                db.prepare("SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id")?
                    .query_map((&t, kind), |r| r.get::<_, String>(0))?
                    .map(|raw| Ok(serde_json::from_str(&raw?)?))
                    .collect()
            };
            let unavailable: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE operation='native_command_output'
                 AND json_extract(result_json,'$.observation.failure') IN
                 ('native_verification_sandbox_unavailable','native_verification_sandbox_unavailable_for_base'))",
                [], |r| r.get(0))?;
            Ok((
                unavailable,
                events("VERIFICATION_RERUN")?,
                events("VERIFIER_BASE_CHECKED")?,
                events("VERIFIER_BROKEN")?,
                events("VERIFICATION_REPAIR_UNROUTED")?,
                events("VERIFICATION_FAILED")?,
            ))
        }).unwrap()).await.unwrap();
        let (unavailable, reruns, checked, broken, unrouted, failed) = events;
        if unavailable {
            println!("native verification sandbox unavailable: scenario not run");
        } else {
            assert_eq!(reruns.len(), 1, "{reruns:?}");
            assert_eq!(reruns[0]["class"], "test_failure");
            assert_eq!(reruns[0]["exclusive"], true);
            assert_eq!(checked.len(), 1, "{checked:?}");
            assert_eq!(checked[0]["verdict"], "identical", "{checked:?}");
            assert_eq!(
                checked[0]["base"],
                json!(checkout.worktree.as_ref().unwrap().base_sha)
            );
            assert_eq!(broken.len(), 1);
            assert_eq!(broken[0]["argv"], command);
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0]["failure_classes"][0]["class"], "test_failure");
            assert_eq!(unrouted[0]["reason"], "verifier_broken", "{unrouted:?}");
            assert!(std::fs::read_dir(&scratch)
                .map(|entries| entries
                    .flatten()
                    .all(|e| !e.file_name().to_string_lossy().starts_with("verify-base")))
                .unwrap_or(true));
        }
        tokio::task::spawn_blocking(move || drop(host))
            .await
            .unwrap();
    }
}
