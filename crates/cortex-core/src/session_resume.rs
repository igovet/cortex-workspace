//! Which earlier engine session a worker attempt may continue instead of starting a
//! new one, decided only from recorded state.
//!
//! A worker session's identity is recorded when it is configured
//! (`NATIVE_SESSION_CONFIGURED`: engine session id, engine, model, parameters, the
//! working directory and checkout it was created with, the instructions' digest). A
//! later attempt continues that session (`session/load` on a new engine process) in
//! three cases, each only when the host also confirms that the engine advertised
//! `loadSession` and that the route, checkout and instructions are unchanged:
//!
//! - `retry_checkpoint`: the node is retried after an infrastructure interruption
//!   (the runtime's checkpoint stays the continuation prompt);
//! - `review_repair`: the node is re-executed after its own independent review
//!   requested changes (the findings are the continuation prompt);
//! - `same_role_node`: the next node of the same task revision overlaps the paths of
//!   a node the session just completed and the session's reported context is small.
//!
//! A session is continued at most once per holder: [`claim_tx`] records the claim in
//! the transaction that decides it, so two attempts never load the same session. The
//! earlier attempt's channel is revoked before any claim (checked here); the new
//! attempt always has its own channel and credentials, so nothing the saved history
//! shows can act. The host records which path an attempt took as `NATIVE_SESSION_PATH`
//! (`resumed` or `fresh`, with the reason and what the engine replayed) in the
//! transaction that records the session's configuration.
use crate::{lifecycle::event_tx, scheduler::retry::infrastructure_class, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

pub const CONFIGURED: &str = "NATIVE_SESSION_CONFIGURED";
pub const CLAIMED: &str = "NATIVE_SESSION_RESUME_CLAIMED";
pub const PATH: &str = "NATIVE_SESSION_PATH";
/// The reported tokens of a session's latest turn above which the next node does
/// not continue it: a long context is re-read at every call, so a fresh session
/// with the brief is cheaper than carrying it.
pub const CONTEXT_LIMIT_TOKENS: u64 = 120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    RetryCheckpoint,
    ReviewRepair,
    SameRoleNode,
}
impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::RetryCheckpoint => "retry_checkpoint",
            Kind::ReviewRepair => "review_repair",
            Kind::SameRoleNode => "same_role_node",
        }
    }
    /// The runtime's note placed in the brief of a continued session.
    pub fn note(self) -> &'static str {
        match self {
            Kind::RetryCheckpoint => "Your earlier engine session for this assignment is continued after an interruption. The recorded checkpoint in this brief is authoritative for what already ran.",
            Kind::ReviewRepair => "Your earlier engine session for this node is continued so you can repair it. The review findings in this brief are authoritative.",
            Kind::SameRoleNode => "Your earlier engine session is continued for a new node whose paths overlap your last one. Only this brief's assignment is current; the earlier node's work is finished.",
        }
    }
}

/// A saved session an attempt may continue, as recorded when it was configured.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub kind: Kind,
    pub session: String,
    pub holder_assignment: String,
    pub engine: String,
    pub model: String,
    pub parameters: Value,
    pub cwd: Option<String>,
    pub worktree: Option<String>,
    pub profile: Option<String>,
    pub read_only: Option<bool>,
    pub instructions_sha256: Option<String>,
}
#[derive(Debug, Default)]
pub struct Lookup {
    pub candidate: Option<Candidate>,
    /// Why a possible continuation was not offered (`None` when none was possible).
    pub skipped: Option<&'static str>,
}

fn paths_overlap(a: &[String], b: &[String]) -> bool {
    let norm = |p: &str| p.trim_matches('/').trim_start_matches("./").to_owned();
    a.iter().any(|x| {
        let x = norm(x);
        b.iter().any(|y| {
            let y = norm(y);
            x.is_empty()
                || y.is_empty()
                || x == "."
                || y == "."
                || x == y
                || x.starts_with(&format!("{y}/"))
                || y.starts_with(&format!("{x}/"))
        })
    })
}

fn channels_ended(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM trusted_channels WHERE task_id=? AND assignment_id=? AND revoked_at IS NULL)",
        (task, assignment),
        |r| r.get(0),
    )?)
}

/// The latest configuration of `session` (its current holder), if it is `assignment`'s.
fn configured_by(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<(i64, Value)>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type=?
             AND json_extract(payload_json,'$.assignment')=? ORDER BY id DESC LIMIT 1",
            (task, CONFIGURED, assignment),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((id, raw)) => Some((id, serde_json::from_str(&raw)?)),
        None => None,
    })
}

fn candidate_from(kind: Kind, holder: &str, configured: &Value) -> Option<Candidate> {
    Some(Candidate {
        kind,
        session: configured["session"].as_str()?.to_owned(),
        holder_assignment: holder.to_owned(),
        engine: configured["engine"].as_str()?.to_owned(),
        model: configured["model"].as_str()?.to_owned(),
        parameters: configured["parameters"].clone(),
        cwd: configured["cwd"].as_str().map(str::to_owned),
        worktree: configured["worktree"].as_str().map(str::to_owned),
        profile: configured["profile"].as_str().map(str::to_owned),
        read_only: configured["read_only"].as_bool(),
        instructions_sha256: configured["instructions_sha256"]
            .as_str()
            .map(str::to_owned),
    })
}

fn claimed(db: &Connection, task: &str, session: &str, holder: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=?
         AND json_extract(payload_json,'$.session')=? AND json_extract(payload_json,'$.from_assignment')=?)",
        (task, CLAIMED, session, holder),
        |r| r.get(0),
    )?)
}

/// The session's latest reported turn total, from the usage records of its attempts.
fn reported_context(db: &Connection, task: &str, session: &str) -> CoreResult<Option<u64>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT tokens_json FROM usage_records WHERE task_id=? AND basis='engine_reported'
             AND engine_session_ref LIKE ? ORDER BY created_at DESC,rowid DESC LIMIT 1",
            (task, format!("%:{session}")),
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let tokens: Value = serde_json::from_str(&raw)?;
    if let Some(total) = tokens["totalTokens"].as_u64() {
        return Ok(Some(total));
    }
    let parts: Vec<u64> = [
        "inputTokens",
        "outputTokens",
        "cachedReadTokens",
        "cachedWriteTokens",
    ]
    .iter()
    .filter_map(|f| tokens[*f].as_u64())
    .collect();
    Ok((!parts.is_empty()).then(|| parts.iter().sum()))
}

/// The saved session `assignment` (a running execution assignment) may continue, if
/// any. Read-only: nothing is claimed here.
pub fn find_tx(db: &Connection, task: &str, assignment: &str) -> CoreResult<Lookup> {
    let current: Option<(i64, String, String)> = db
        .query_row(
            "SELECT revision,node_id,coalesce(scope_json,'[]') FROM runtime_nodes
             WHERE task_id=? AND assignment_ref=? AND stage='execution'",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((revision, node, scope)) = current else {
        return Ok(Lookup::default());
    };
    let retry: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED' AND actor='runtime'
             AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=? ORDER BY id DESC LIMIT 1",
            (task, &node, revision),
            |r| r.get(0),
        )
        .optional()?;
    if let Some(raw) = retry {
        let retry: Value = serde_json::from_str(&raw)?;
        let Some(previous) = retry["previous_assignment"]
            .as_str()
            .filter(|p| *p != assignment)
        else {
            return Ok(Lookup {
                candidate: None,
                skipped: Some("no_predecessor"),
            });
        };
        let kind = if retry["reason"] == "node_review_changes_requested" {
            Kind::ReviewRepair
        } else if retry["failure_class"]
            .as_str()
            .is_some_and(infrastructure_class)
        {
            Kind::RetryCheckpoint
        } else {
            // A quality failure (a refused result, a degenerate turn) starts clean.
            return Ok(Lookup {
                candidate: None,
                skipped: Some("quality_failure"),
            });
        };
        return holder(db, task, previous, kind);
    }
    let scope: Vec<String> = serde_json::from_str(&scope).unwrap_or_default();
    let mut skipped = None;
    let nodes = db
        .prepare(
            "SELECT assignment_ref,coalesce(scope_json,'[]') FROM runtime_nodes
             WHERE task_id=? AND revision=? AND stage='execution' AND status='completed'
               AND node_id!=? AND assignment_ref IS NOT NULL",
        )?
        .query_map((task, revision, &node), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut best: Option<(i64, Candidate)> = None;
    for (done, done_scope) in nodes {
        let done_scope: Vec<String> = serde_json::from_str(&done_scope).unwrap_or_default();
        if !paths_overlap(&scope, &done_scope) {
            continue;
        }
        let Some((id, _)) = configured_by(db, task, &done)? else {
            continue;
        };
        let found = holder(db, task, &done, Kind::SameRoleNode)?;
        match found.candidate {
            Some(candidate) => {
                if best.as_ref().is_none_or(|(best_id, _)| id > *best_id) {
                    best = Some((id, candidate));
                }
            }
            None => skipped = skipped.or(found.skipped),
        }
    }
    Ok(match best {
        Some((_, candidate)) => Lookup {
            candidate: Some(candidate),
            skipped: None,
        },
        None => Lookup {
            candidate: None,
            skipped,
        },
    })
}

fn holder(db: &Connection, task: &str, previous: &str, kind: Kind) -> CoreResult<Lookup> {
    let skip = |why| {
        Ok(Lookup {
            candidate: None,
            skipped: Some(why),
        })
    };
    let Some((_, configured)) = configured_by(db, task, previous)? else {
        return skip("no_saved_session");
    };
    let Some(candidate) = candidate_from(kind, previous, &configured) else {
        return skip("no_saved_session");
    };
    if !channels_ended(db, task, previous)? {
        return skip("predecessor_channel_active");
    }
    // The saved session must still belong to `previous`: a later holder owns it.
    let later: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=?
         AND json_extract(payload_json,'$.session')=? AND json_extract(payload_json,'$.assignment')!=?
         AND id>(SELECT max(id) FROM runtime_events WHERE task_id=? AND type=? AND json_extract(payload_json,'$.assignment')=?))",
        (task, CONFIGURED, &candidate.session, previous, task, CONFIGURED, previous),
        |r| r.get(0),
    )?;
    if later || claimed(db, task, &candidate.session, previous)? {
        return skip("session_already_continued");
    }
    if kind == Kind::SameRoleNode {
        match reported_context(db, task, &candidate.session)? {
            None => return skip("context_unknown"),
            Some(total) if total > CONTEXT_LIMIT_TOKENS => return skip("context_too_large"),
            Some(_) => {}
        }
    }
    Ok(Lookup {
        candidate: Some(candidate),
        skipped: None,
    })
}

/// Claim `candidate` for `assignment` (once per holder), in the caller's transaction.
/// `false` when another attempt already claimed it or its holder changed.
pub fn claim_tx(
    db: &Connection,
    task: &str,
    assignment: &str,
    candidate: &Candidate,
) -> CoreResult<bool> {
    let again = holder(db, task, &candidate.holder_assignment, candidate.kind)?;
    if again.candidate.as_ref().map(|c| &c.session) != Some(&candidate.session) {
        return Ok(false);
    }
    event_tx(
        db,
        task,
        CLAIMED,
        json!({"assignment":assignment,"from_assignment":candidate.holder_assignment,
            "session":candidate.session,"kind":candidate.kind.as_str()}),
    )?;
    Ok(true)
}
