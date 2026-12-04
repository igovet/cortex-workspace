//! A second dispatch is a new remote effect even when the first workflow failed.
use cortex_core::{CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug)]
pub(crate) struct Dispatch {
    workflow: String,
    branch: Option<String>,
    repo: Option<String>,
}

pub(crate) fn dispatch(argv: &Value) -> Option<Dispatch> {
    if std::path::Path::new(argv[0].as_str()?).file_name()? != "gh" {
        return None;
    }
    let a: Vec<String> = serde_json::from_value(argv.clone()).ok()?;
    let mut args = a.iter().skip(1);
    let mut words = Vec::new();
    let mut repo = None;
    let mut branch = None;
    while let Some(word) = args.next() {
        match word.as_str() {
            "--help" | "-h" => return None,
            "--repo" | "-R" => repo = args.next().cloned(),
            "--ref" | "-r" => branch = args.next().cloned(),
            "-f" | "-F" | "--field" | "--raw-field" => {
                args.next();
            }
            s if s.starts_with("--repo=") => repo = Some(s[7..].to_owned()),
            s if s.starts_with("--ref=") => branch = Some(s[6..].to_owned()),
            s if s.starts_with("-R") => repo = Some(s[2..].to_owned()),
            s if s.starts_with("-r") => branch = Some(s[2..].to_owned()),
            s if !s.starts_with('-') => words.push(s),
            _ => {}
        }
    }
    let ["workflow", "run", workflow] = words.as_slice() else {
        return None;
    };
    Some(Dispatch {
        workflow: workflow.to_string(),
        branch,
        repo: repo.map(|s| s.to_ascii_lowercase()),
    })
}

fn same(a: &Dispatch, b: &Dispatch) -> bool {
    a.workflow == b.workflow
        && a.branch
            .as_ref()
            .zip(b.branch.as_ref())
            .is_none_or(|(a, b)| a == b)
        && a.repo
            .as_ref()
            .zip(b.repo.as_ref())
            .is_none_or(|(a, b)| a == b)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Previous {
    start: i64,
    reference: String,
    accepted: bool,
    run: Option<(String, String)>,
    status: Option<Status>,
}

fn run_url(s: &str) -> Option<(String, String)> {
    let path = s.trim().strip_prefix("https://github.com/")?;
    let (repo, id) = path.split_once("/actions/runs/")?;
    let (owner, name) = repo.split_once('/')?;
    if [owner, name].iter().any(|s| {
        s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }) || id.parse::<u64>().ok()?.to_string() != id
    {
        return None;
    }
    Some((repo.to_ascii_lowercase(), id.to_owned()))
}

fn output(db: &Connection, task: &str, actor: &str, receipt: &Value) -> CoreResult<Option<String>> {
    let Some(id) = receipt["large_output_id"].as_str() else {
        return Ok(None);
    };
    let data: Option<(String,String)> = db.query_row(
        "SELECT json_extract(r.result_json,'$.reply.structuredContent.output'),l.source_ref
         FROM runtime_requests r JOIN large_outputs l ON l.task_id=r.task_id AND l.owner_scope=r.actor
         WHERE r.task_id=? AND r.actor=? AND r.operation IN ('outside_command','command_run')
           AND json_extract(r.result_json,'$.tool_call_ref')=? AND l.id=? AND l.source_kind='terminal'
           AND l.byte_count=? AND l.byte_count BETWEEN 1 AND 65536 AND l.truncated=0
           AND l.exit_code=? AND l.failure IS NULL AND l.source_ref IS NOT NULL
           AND json_type(r.result_json,'$.reply.structuredContent.output')='text' LIMIT 1",
        (task,actor,receipt["tool_call_ref"].as_str(),id,receipt["byte_count"].as_i64(),receipt["exit_code"].as_i64()),
        |r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    Ok(data.and_then(|(body, hash)| {
        (format!("{:x}", Sha256::digest(body.as_bytes())) == hash).then_some(body)
    }))
}

pub(crate) fn previous(
    db: &Connection,
    task: &str,
    intent: &Dispatch,
) -> CoreResult<Option<Previous>> {
    let mut starts = db.prepare(
        "SELECT id,json_extract(payload_json,'$.ref'),json_extract(payload_json,'$.channel_id'),json_extract(payload_json,'$.argv')
         FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_STARTED'
           AND (json_extract(payload_json,'$.argv[0]')='gh' OR json_extract(payload_json,'$.argv[0]') LIKE '%/gh')
           AND EXISTS(SELECT 1 FROM json_each(payload_json,'$.argv') WHERE value='workflow') ORDER BY id DESC")?;
    let mut rows = starts.query([task])?;
    while let Some(row) = rows.next()? {
        let argv: String = row.get(3)?;
        if !dispatch(&serde_json::from_str(&argv)?).is_some_and(|prior| same(intent, &prior)) {
            continue;
        }
        let start = row.get(0)?;
        let reference: String = row.get(1)?;
        let actor: Option<String> = row.get(2)?;
        let obs: Option<String> = db
            .query_row(
                "SELECT json_extract(payload_json,'$.receipt.observation')
            FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_FINISHED'
              AND json_extract(payload_json,'$.receipt.tool_call_ref')=? ORDER BY id DESC LIMIT 1",
                (task, &reference),
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let receipt: Value = serde_json::from_str(obs.as_deref().unwrap_or("null"))?;
        if receipt["launched"] == false
            && receipt["settled"] == true
            && receipt["failure"] == "command_not_started"
        {
            continue;
        }
        let accepted =
            receipt["settled"] == true && receipt["exit_code"] == 0 && receipt["failure"].is_null();
        let run = match actor.filter(|_| accepted) {
            Some(actor) => output(db, task, &actor, &receipt)?.and_then(|s| run_url(&s)),
            None => None,
        };
        let status = if let Some((repo, id)) = &run {
            observation(db, task, start, repo, id)?
        } else {
            None
        };
        return Ok(Some(Previous {
            start,
            reference,
            accepted,
            run,
            status,
        }));
    }
    Ok(None)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Status {
    reference: String,
    operation: &'static str,
    exit: Option<i64>,
    conclusion: Option<String>,
    steps: Option<(usize, usize, usize)>,
}

fn step_counts(body: &str) -> Option<(usize, usize, usize)> {
    // gh watch repeats the job table at each refresh. Count only the last snapshot.
    let jobs = body
        .rsplit_once("\nJOBS\n")?
        .1
        .split("\nANNOTATIONS")
        .next()?;
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    for line in jobs.lines() {
        if line.starts_with("  ✓ ") {
            passed += 1
        }
        if line.starts_with("  X ") {
            failed += 1
        }
        if line.starts_with("  - ") {
            skipped += 1
        }
    }
    (passed + failed + skipped > 0).then_some((passed, failed, skipped))
}

fn observation(
    db: &Connection,
    task: &str,
    after: i64,
    repo: &str,
    id: &str,
) -> CoreResult<Option<Status>> {
    let mut stmt=db.prepare("SELECT json_extract(payload_json,'$.receipt.argv'),json_extract(payload_json,'$.receipt.observation')
        FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_FINISHED' AND id>?
        AND (json_extract(payload_json,'$.receipt.argv[0]')='gh' OR json_extract(payload_json,'$.receipt.argv[0]') LIKE '%/gh') AND json_extract(payload_json,'$.receipt.argv[1]')='run'
        AND json_extract(payload_json,'$.receipt.argv[2]') IN ('watch','view') AND json_extract(payload_json,'$.receipt.argv[3]')=? ORDER BY id DESC")?;
    let mut rows = stmt.query((task, after, id))?;
    while let Some(r) = rows.next()? {
        let argv: Vec<String> = serde_json::from_str(&r.get::<_, String>(0)?)?;
        let obs: Value = serde_json::from_str(&r.get::<_, String>(1)?)?;
        if obs["settled"] != true || obs["failure"].is_string() {
            continue;
        }
        let Some(reference) = obs["tool_call_ref"].as_str() else {
            continue;
        };
        let actor:Option<String>=db.query_row("SELECT json_extract(payload_json,'$.channel_id') FROM runtime_events
            WHERE task_id=? AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.ref')=? ORDER BY id DESC LIMIT 1",
            (task,reference),|row|row.get(0)).optional()?.flatten();
        let body = match actor {
            Some(actor) => output(db, task, &actor, &obs)?,
            None => None,
        };
        let exit = obs["exit_code"].as_i64();
        let mut status = Status {
            reference: reference.to_owned(),
            operation: "watch",
            exit,
            conclusion: None,
            steps: None,
        };
        if argv[2] == "watch"
            && argv.windows(2).any(|p| {
                matches!(p[0].as_str(), "--repo" | "-R") && p[1].eq_ignore_ascii_case(repo)
            })
            && argv.iter().any(|s| s == "--exit-status")
        {
            status.steps = body.as_deref().and_then(step_counts);
            return Ok(Some(status));
        }
        // Only consume the unmodified GitHub JSON. A model-provided formatter could print arbitrary conclusions.
        if argv[2] == "view" && argv.len() == 6 && argv[4] == "--json" && exit == Some(0) {
            let Some(data) = body.and_then(|s| serde_json::from_str::<Value>(&s).ok()) else {
                continue;
            };
            if data["url"].as_str().and_then(run_url) != Some((repo.to_owned(), id.to_owned())) {
                continue;
            }
            if data["databaseId"]
                .as_u64()
                .map(|n| n.to_string())
                .as_deref()
                != Some(id)
            {
                continue;
            }
            if let Some(conclusion) = data["conclusion"].as_str().filter(|s| {
                matches!(
                    *s,
                    "success"
                        | "failure"
                        | "cancelled"
                        | "timed_out"
                        | "skipped"
                        | "neutral"
                        | "action_required"
                        | "stale"
                        | "startup_failure"
                )
            }) {
                status.operation = "view";
                status.conclusion = Some(conclusion.to_owned());
                return Ok(Some(status));
            }
        }
    }
    Ok(None)
}

impl Previous {
    pub(crate) fn message(&self, ru: bool) -> String {
        let dispatch = if self.accepted {
            if ru {
                "принята (exit 0)"
            } else {
                "accepted (exit 0)"
            }
        } else if ru {
            "результат отправки не подтверждён"
        } else {
            "dispatch outcome unconfirmed"
        };
        let run = self
            .run
            .as_ref()
            .map(|(repo, id)| format!("{repo}/actions/runs/{id}"))
            .unwrap_or_else(|| {
                if ru {
                    "ID запуска не подтверждён".into()
                } else {
                    "run ID unconfirmed".into()
                }
            });
        let status = match &self.status {
            Some(status) => {
                let mut summary = format!(
                    "gh run {}: {}, exit {}",
                    status.operation,
                    status.reference,
                    status
                        .exit
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "?".into())
                );
                if let Some(conclusion) = &status.conclusion {
                    summary.push_str(&format!(", {conclusion}"))
                }
                if let Some((passed, failed, skipped)) = status.steps {
                    if ru {
                        summary.push_str(&format!(
                            ". Шаги: успешно {passed}, ошибка {failed}, пропущено {skipped}"
                        ));
                    } else {
                        summary.push_str(&format!(
                            ". Steps: {passed} succeeded, {failed} failed, {skipped} skipped"
                        ));
                    }
                }
                summary
            }
            None if ru => "статус workflow не подтверждён".into(),
            None => "workflow status unconfirmed".into(),
        };
        if ru {
            format!("Предыдущая отправка {}: {dispatch}. Workflow: {run}. {status}. Шаги, уже выполненные на сервере, могли изменить production. Разрешить одну новую отправку?",self.reference)
        } else {
            format!("Previous dispatch {}: {dispatch}. Workflow: {run}. {status}. Completed remote steps may already have taken effect. Allow one new dispatch?",self.reference)
        }
    }
}

/// Compare again in the writer transaction that records the new command start.
pub(crate) fn require_current(
    db: &Connection,
    task: &str,
    argv: &Value,
    approved: Option<&Previous>,
) -> CoreResult<()> {
    if let Some(intent) = dispatch(argv) {
        if previous(db, task, &intent)?.as_ref() != approved {
            return Err(CoreError::Refused(
                "workflow_dispatch_requires_new_owner_decision",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn concurrent_grants_are_fenced_by_the_exact_dispatch_and_unknown_run_stays_unknown() {
        let path =
            std::env::temp_dir().join(format!("workflow-{}.sqlite", crate::identity().unwrap()));
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id TEXT,type TEXT,payload_json TEXT);").unwrap();
        let argv = json!([
            "gh",
            "workflow",
            "run",
            "deploy.yml",
            "--ref",
            "main",
            "-f",
            "mode=deploy"
        ]);
        let event = |kind: &str, data: Value| {
            db.execute(
                "INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t',?,?)",
                (kind, data.to_string()),
            )
            .unwrap()
        };
        require_current(&db, "t", &argv, None).unwrap();
        event(
            "NATIVE_COMMAND_STARTED",
            json!({"argv":argv,"ref":"first","channel_id":"worker-1"}),
        );
        // A second transaction that inspected an empty history cannot launch on that basis.
        assert!(require_current(&db, "t", &argv, None).is_err());
        let target = dispatch(&argv).unwrap();
        let unknown = previous(&db, "t", &target).unwrap().unwrap();
        assert!(!unknown.accepted);
        event(
            "NATIVE_COMMAND_FINISHED",
            json!({"receipt":{"tool_call_ref":"first","observation":{
            "tool_call_ref":"first","exit_code":0,"settled":true}}}),
        );
        assert!(require_current(&db, "t", &argv, Some(&unknown)).is_err());
        let approved = previous(&db, "t", &target).unwrap().unwrap();
        assert!(approved.accepted && approved.run.is_none() && approved.status.is_none());
        drop(db);
        // No in-process fence survives. Two writers reopened from the same
        // persisted owner decision compete for the next command start.
        let barrier = std::sync::Barrier::new(2);
        let launches = std::thread::scope(|scope| {
            let launch = || {
                let mut db = Connection::open(&path).unwrap();
                barrier.wait();
                let tx = db
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                if require_current(&tx, "t", &argv, Some(&approved)).is_err() {
                    return 0;
                }
                tx.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','NATIVE_COMMAND_STARTED',?)",
                    [json!({"argv":argv,"ref":"second","channel_id":"worker-2"}).to_string()]).unwrap();
                tx.commit().unwrap();
                1
            };
            let first = scope.spawn(launch);
            let second = scope.spawn(launch);
            first.join().unwrap() + second.join().unwrap()
        });
        assert_eq!(launches, 1);
        let db = Connection::open(&path).unwrap();
        assert!(require_current(&db, "t", &argv, Some(&approved)).is_err());
        for independent in [
            json!(["gh", "run", "view", "42"]),
            json!(["gh", "workflow", "run", "validation.yml", "--ref", "main"]),
            json!(["gh", "workflow", "run", "deploy.yml", "--ref", "dev"]),
            json!(["gh", "workflow", "run", "deploy.yml", "--help"]),
        ] {
            require_current(&db, "t", &independent, None).unwrap();
        }
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}
