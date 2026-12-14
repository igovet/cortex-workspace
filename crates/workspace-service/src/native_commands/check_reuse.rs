//! Reuse of a passing check receipt for an exact rerun at the same project revision.
//!
//! A worker that runs exactly the same test or check command again (same argv, same
//! cwd, same channel) while the project digest its passing receipt recorded is still
//! current gets that receipt back, marked `reused` with its original `tool_call_ref`,
//! instead of a second run. Only test and check invocations qualify, and only when the
//! earlier run passed (complete, exit code 0), recorded a revision digest (the digest
//! before and after the run matched) and recorded no changed project path. Each reuse
//! is a `NATIVE_COMMAND_REUSED` event.
use cortex_core::{
    channels::{Credential, Identity},
    lifecycle,
    store::executor::StoreExecutor,
    CoreResult,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !name.as_bytes()[0].is_ascii_digit()
    })
}

/// The words after launcher prefixes (`env` with its assignments, `timeout`, `nice`,
/// leading variable assignments).
fn command_words(mut words: &[String]) -> &[String] {
    loop {
        let Some(head) = words.first() else {
            return words;
        };
        if assignment(head) {
            words = &words[1..];
            continue;
        }
        match base(head) {
            "env" => {
                words = &words[1..];
                while words
                    .first()
                    .is_some_and(|w| w.starts_with('-') || assignment(w))
                {
                    words = &words[1..];
                }
            }
            "timeout" | "nice" => {
                let timeout = base(head) == "timeout";
                words = &words[1..];
                while let Some(option) = words.first().filter(|w| w.starts_with('-')) {
                    let skip = if ["-s", "--signal", "-k", "--kill-after", "-n", "--adjustment"]
                        .contains(&option.as_str())
                    {
                        2
                    } else {
                        1
                    };
                    words = words.get(skip..).unwrap_or(&[]);
                }
                if timeout {
                    words = words.get(1..).unwrap_or(&[]);
                }
            }
            _ => return words,
        }
    }
}

/// The one check command of an inline `sh`/`bash -c` script after its setup
/// (`umask`, `cd`, `export`, `set`), as plain words. `None` for any other script.
fn script_check(words: &[String]) -> Option<Vec<String>> {
    let (shell, rest) = words.split_first()?;
    if !matches!(base(shell), "sh" | "bash" | "dash" | "zsh") {
        return None;
    }
    let (flag, rest) = rest.split_first()?;
    if !matches!(flag.as_str(), "-c" | "-lc" | "-ec" | "-euc") {
        return None;
    }
    let script = rest.first()?;
    if script.contains(['|', '>', '<', '`', '(', ')', '\\']) || script.contains("$(") {
        return None;
    }
    let mut segments = script
        .split(['\n', ';'])
        .flat_map(|part| part.split("&&"))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let last = segments.pop()?;
    let setup = segments.iter().all(|segment| {
        matches!(
            segment.split_whitespace().next(),
            Some("umask" | "cd" | "export" | "set")
        )
    });
    if !setup || last.contains('&') {
        return None;
    }
    Some(
        last.split_whitespace()
            .map(|word| word.trim_matches(['\'', '"']).to_owned())
            .collect(),
    )
}

/// The first non-option word of `words` and the words after it.
fn subcommand(words: &[String]) -> Option<(&str, &[String])> {
    let index = words
        .iter()
        .position(|w| !w.starts_with('-') && !w.starts_with('+'))?;
    Some((words[index].as_str(), &words[index + 1..]))
}

fn has(words: &[String], flag: &str) -> bool {
    words
        .iter()
        .any(|w| w == flag || w.starts_with(&format!("{flag}=")))
}

/// A package-manager script name that runs tests or checks.
fn check_script(name: &str) -> bool {
    ["test", "lint", "check", "typecheck", "type-check", "verify"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        && !name.contains("fix")
        && !name.contains("watch")
}

/// Whether `words` (launcher prefixes removed) run a known test, lint, type-check or
/// format-check tool in a non-fixing, non-watching mode.
fn check_invocation(words: &[String]) -> bool {
    let Some((head, args)) = words.split_first() else {
        return false;
    };
    let fixes = has(args, "--fix") || has(args, "--write") || has(args, "--watch");
    match base(head) {
        "cargo" => match subcommand(args) {
            Some(("test" | "check" | "nextest", _)) => true,
            Some(("clippy", rest)) => !has(rest, "--fix"),
            Some(("fmt", rest)) => has(rest, "--check"),
            _ => false,
        },
        "cortex-xtask.sh" | "cortex-xtask" => match subcommand(args) {
            Some(("test-fast" | "check-generated", _)) => true,
            Some(("profiles" | "package", rest)) => rest.first().is_some_and(|w| w == "check"),
            _ => false,
        },
        "go" => matches!(subcommand(args), Some(("test" | "vet", _))),
        "pytest" | "py.test" | "mypy" | "pyright" | "jest" | "shellcheck" | "phpunit" | "rspec"
        | "ctest" | "flake8" | "pylint" => !fixes,
        "vitest" => (has(args, "run") || has(args, "--run")) && !fixes,
        "tsc" | "vue-tsc" => has(args, "--noEmit"),
        "eslint" => !fixes,
        "ruff" => matches!(subcommand(args), Some(("check", _))) && !fixes,
        "prettier" | "black" | "rustfmt" => has(args, "--check") && !fixes,
        "python" | "python3" => {
            args.first().is_some_and(|w| w == "-m")
                && args
                    .get(1)
                    .is_some_and(|m| matches!(m.as_str(), "pytest" | "mypy" | "unittest"))
        }
        "npx" | "bunx" => {
            let rest = args
                .iter()
                .position(|w| !w.starts_with('-'))
                .map_or(&[][..], |index| &args[index..]);
            check_invocation(rest)
        }
        "npm" | "pnpm" | "yarn" | "bun" => match subcommand(args) {
            Some(("test" | "t", _)) => true,
            Some(("run" | "run-script", rest)) => rest.first().is_some_and(|s| check_script(s)),
            Some(("exec", rest)) => check_invocation(rest),
            Some((script, _)) if base(head) != "npm" => check_script(script),
            _ => false,
        },
        "make" => {
            let targets: Vec<&String> = args.iter().filter(|w| !w.starts_with('-')).collect();
            !targets.is_empty()
                && targets
                    .iter()
                    .all(|t| matches!(t.as_str(), "test" | "check" | "lint"))
        }
        _ => false,
    }
}

/// Whether `argv` runs a test or check whose passing receipt may stand for an exact
/// rerun at the same project digest: a known test, lint, type-check or format-check
/// invocation, directly, behind `env`/`timeout`/`nice`, or as the one check after the
/// setup of an inline shell script. A command that fixes, writes, watches, installs,
/// builds, deploys or publishes never qualifies.
pub(crate) fn reusable_check(argv: &[String]) -> bool {
    if cortex_core::lifecycle::completion::trivial_command(argv) {
        return false;
    }
    let words = command_words(argv);
    match script_check(words) {
        Some(check) => check_invocation(command_words(&check)),
        None => check_invocation(words),
    }
}

/// Whether a settled receipt passed and is bound to a revision digest.
fn passed(receipt: &Value) -> Option<&str> {
    (receipt["settled"] == true
        && receipt["complete"] == true
        && receipt["exit_code"] == 0
        && receipt["failure"].is_null()
        && receipt["launched"] != false)
        .then(|| receipt["revision_digest"].as_str())
        .flatten()
}

/// The latest settled receipt of exactly this command (argv and cwd) on this channel,
/// when it passed and its run recorded no changed project path: (receipt, digest).
pub(crate) fn latest_passing_tx(
    db: &rusqlite::Connection,
    task: &str,
    channel: &str,
    argv: &[String],
    cwd: &Path,
) -> CoreResult<Option<(Value, String)>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=?
             AND operation IN ('command_run','outside_command')
             AND json_extract(result_json,'$.settled')=1
             AND json_extract(result_json,'$.argv')=json(?)
             AND json_extract(result_json,'$.cwd')=?
             ORDER BY rowid DESC LIMIT 1",
            (
                task,
                channel,
                serde_json::to_string(argv)?,
                cwd.to_string_lossy(),
            ),
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let receipt: Value = serde_json::from_str(&raw)?;
    let Some(digest) = passed(&receipt).map(str::to_owned) else {
        return Ok(None);
    };
    let Some(reference) = receipt["tool_call_ref"].as_str() else {
        return Ok(None);
    };
    let finished: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_FINISHED'
             AND json_extract(payload_json,'$.receipt.tool_call_ref')=? ORDER BY id DESC LIMIT 1",
            (task, reference),
            |row| row.get(0),
        )
        .optional()?;
    let finished: Value = serde_json::from_str(finished.as_deref().unwrap_or("null"))?;
    let observation = &finished["receipt"]["observation"];
    let unchanged = observation["changed_paths_complete"] == true
        && observation["changed_paths"]
            .as_array()
            .is_some_and(Vec::is_empty);
    Ok(unchanged.then_some((receipt, digest)))
}

/// The reply that hands back an earlier passing receipt instead of a rerun.
pub(crate) fn reused_reply(receipt: &Value) -> Value {
    let mut reply = receipt["reply"]["structuredContent"]
        .as_object()
        .map_or_else(
            || receipt.clone(),
            |_| receipt["reply"]["structuredContent"].clone(),
        );
    if let Some(object) = reply.as_object_mut() {
        for field in ["handle", "reply", "origin_attempt", "reply_deferred"] {
            object.remove(field);
        }
    }
    let reference = reply["tool_call_ref"].clone();
    reply["reused"] = json!(true);
    reply["reused_from"] = reference;
    reply["message"] = json!("Not run again: this exact command (same argv and cwd) already passed on this channel at the current project digest, and nothing it depends on in the project has changed since. This is its original receipt; cite its tool_call_ref. Change a file it checks, or the command, to run it again.");
    reply
}

/// A passing receipt to return for this exact rerun of a test or check command, after
/// recording the reuse; `None` runs the command normally.
pub(super) async fn reuse(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    identity: &Identity,
    root: &Path,
    cwd: &Path,
    argv: &[String],
    key: &str,
) -> CoreResult<Option<Value>> {
    if identity.assignment.is_none() || !reusable_check(argv) {
        return Ok(None);
    }
    let (task, channel, words, at) = (
        identity.task.clone(),
        credential.channel_id.clone(),
        argv.to_vec(),
        cwd.to_path_buf(),
    );
    let candidate =
        super::recv(executor.read(move |db| latest_passing_tx(db, &task, &channel, &words, &at))?)
            .await?;
    let Some((receipt, digest)) = candidate else {
        return Ok(None);
    };
    // The same project digest the receipt recorded before and after its run.
    if super::check_digest(root.to_path_buf(), argv)
        .await
        .as_deref()
        != Some(digest.as_str())
    {
        return Ok(None);
    }
    let (c, i, k) = (credential.clone(), identity.clone(), key.to_owned());
    let reference = receipt["tool_call_ref"].clone();
    super::recv(executor.write(move |db| {
        let current = cortex_core::channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        if current != i {
            return Err(cortex_core::CoreError::Refused("channel_or_access_changed"));
        }
        lifecycle::event_tx(
            db,
            &i.task,
            "NATIVE_COMMAND_REUSED",
            json!({"ref":reference,"channel_id":c.channel_id,"attempt":i.attempt,
                "request_key":k,"revision_digest":digest}),
        )?;
        Ok(())
    })?)
    .await?;
    Ok(Some(reused_reply(&receipt)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn only_test_and_check_invocations_are_reusable() {
        for yes in [
            &["cargo", "test", "-p", "cortex-core"][..],
            &[
                "/home/u/.cargo/bin/cargo",
                "test",
                "--locked",
                "--offline",
                "-p",
                "a",
                "-p",
                "b",
            ],
            &[
                "timeout",
                "900",
                "/home/u/.cargo/bin/cargo",
                "clippy",
                "--",
                "-D",
                "warnings",
            ],
            &["env", "RUST_MIN_STACK=1", "cargo", "check"],
            &["cargo", "fmt", "--all", "--check"],
            &[
                "bash",
                "-c",
                "umask 022 && timeout 900 /home/u/.cargo/bin/cargo test -p x",
            ],
            &["npx", "vitest", "run", "src/a.test.ts"],
            &["npx", "tsc", "--noEmit", "-p", "."],
            &["npm", "test"],
            &["npm", "run", "test:unit"],
            &["pnpm", "lint"],
            &["pytest", "-q"],
            &["python3", "-m", "pytest"],
            &["go", "test", "./..."],
            &["make", "test"],
            &["scripts/cortex-xtask.sh", "test-fast"],
            &["scripts/cortex-xtask.sh", "package", "check"],
        ] {
            assert!(reusable_check(&argv(yes)), "{yes:?}");
        }
        for no in [
            &["cargo", "build"][..],
            &["cargo", "clippy", "--fix"],
            &["cargo", "fmt", "--all"],
            &["cargo", "run", "--bin", "x"],
            &["cargo", "publish"],
            &["npx", "eslint", "--fix", "."],
            &["npx", "vitest"],
            &["npm", "install"],
            &["npm", "run", "build"],
            &["npm", "run", "lint:fix"],
            &["git", "push"],
            &["docker", "compose", "up", "-d"],
            &["bash", "scripts/test-integration.sh"],
            &["bash", "-c", "cargo test | tee out.log"],
            &["bash", "-c", "rm -rf target && cargo test"],
            &["bash", "-c", "cargo test; cargo build"],
            &["make", "install"],
            &["rg", "-n", "x", "src"],
            &["ls"],
        ] {
            assert!(!reusable_check(&argv(no)), "{no:?}");
        }
    }

    fn store() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../../cortex-core/src/store/schema.sql"))
            .unwrap();
        db.execute_batch(
            "INSERT INTO tasks VALUES ('t','/project','now');
            INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
              VALUES ('t','EXECUTING',1,'work','now','now');",
        )
        .unwrap();
        db
    }

    fn record(db: &rusqlite::Connection, key: &str, channel: &str, receipt: Value, changed: Value) {
        db.execute(
            "INSERT INTO runtime_requests VALUES ('t',?,?,'command_run','digest',?)",
            (key, channel, receipt.to_string()),
        )
        .unwrap();
        let mut observation = json!({"changed_paths_complete":true,"changed_paths":changed});
        if changed.is_null() {
            observation = json!({"changed_paths_complete":false});
        }
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_COMMAND_FINISHED",
            json!({"receipt":{"tool_call_ref":receipt["tool_call_ref"],"argv":receipt["argv"],
                "observation":observation}}),
        )
        .unwrap();
    }

    /// Measured: one four-crate cargo test was rerun 75 times at the same revision. The
    /// latest passing receipt of exactly that command on the same channel, with no
    /// recorded project change, is the one reused; anything else runs again.
    #[test]
    fn the_latest_passing_unchanged_receipt_of_the_exact_command_is_reused() {
        let db = store();
        let test = argv(&["cargo", "test", "-p", "a", "-p", "b", "-p", "c", "-p", "d"]);
        let cwd = Path::new("/project");
        let passing = |reference: &str| {
            json!({"tool_call_ref":reference,"argv":test,"cwd":"/project","settled":true,
                "complete":true,"exit_code":0,"failure":null,"revision_digest":"rev-1",
                "output":"test result: ok","handle":{"reference":reference}})
        };
        assert!(latest_passing_tx(&db, "t", "ch", &test, cwd)
            .unwrap()
            .is_none());
        record(
            &db,
            "first",
            "ch",
            passing("native-command:first"),
            json!([]),
        );
        let (receipt, digest) = latest_passing_tx(&db, "t", "ch", &test, cwd)
            .unwrap()
            .unwrap();
        assert_eq!(receipt["tool_call_ref"], "native-command:first");
        assert_eq!(digest, "rev-1");
        let reply = reused_reply(&receipt);
        assert_eq!(reply["reused"], true);
        assert_eq!(reply["reused_from"], "native-command:first");
        assert_eq!(reply["tool_call_ref"], "native-command:first");
        assert_eq!(reply["exit_code"], 0);
        assert!(reply.get("handle").is_none());
        // Another channel, another cwd or other argv never see it.
        assert!(latest_passing_tx(&db, "t", "other", &test, cwd)
            .unwrap()
            .is_none());
        assert!(
            latest_passing_tx(&db, "t", "ch", &test, Path::new("/project/sub"))
                .unwrap()
                .is_none()
        );
        assert!(
            latest_passing_tx(&db, "t", "ch", &argv(&["cargo", "test"]), cwd)
                .unwrap()
                .is_none()
        );
        // A later failing run of the same command is the latest outcome: no reuse.
        let mut failing = passing("native-command:second");
        failing["exit_code"] = json!(101);
        failing["complete"] = json!(true);
        record(&db, "second", "ch", failing, json!([]));
        assert!(latest_passing_tx(&db, "t", "ch", &test, cwd)
            .unwrap()
            .is_none());
        // A pass that recorded a changed project path (or no complete listing) is not a
        // read-only check run.
        record(
            &db,
            "third",
            "ch",
            passing("native-command:third"),
            json!(["src/a.rs"]),
        );
        assert!(latest_passing_tx(&db, "t", "ch", &test, cwd)
            .unwrap()
            .is_none());
        record(
            &db,
            "fourth",
            "ch",
            passing("native-command:fourth"),
            Value::Null,
        );
        assert!(latest_passing_tx(&db, "t", "ch", &test, cwd)
            .unwrap()
            .is_none());
        // A pass without a revision digest (the project changed during the run) is not
        // bound to a revision.
        let mut unbound = passing("native-command:fifth");
        unbound["revision_digest"] = Value::Null;
        record(&db, "fifth", "ch", unbound, json!([]));
        assert!(latest_passing_tx(&db, "t", "ch", &test, cwd)
            .unwrap()
            .is_none());
        record(
            &db,
            "sixth",
            "ch",
            passing("native-command:sixth"),
            json!([]),
        );
        let (receipt, _) = latest_passing_tx(&db, "t", "ch", &test, cwd)
            .unwrap()
            .unwrap();
        assert_eq!(receipt["tool_call_ref"], "native-command:sixth");
    }

    #[test]
    fn a_host_receipt_is_reused_from_its_reply() {
        let receipt = json!({"tool_call_ref":"native-command:host","settled":true,"complete":true,
            "exit_code":0,"revision_digest":"rev","origin_attempt":"a","reply_deferred":true,
            "reply":{"structuredContent":{"tool_call_ref":"native-command:host","exit_code":0,
                "output":"ok","settled":true,"complete":true}}});
        let reply = reused_reply(&receipt);
        assert_eq!(reply["output"], "ok");
        assert_eq!(reply["reused_from"], "native-command:host");
        assert!(reply.get("origin_attempt").is_none() && reply.get("reply").is_none());
    }
}
