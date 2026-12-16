//! Which earlier engine session a worker attempt may continue instead of starting a
//! new one, decided only from recorded state.
//!
//! A worker session's identity is recorded when it is configured
//! (`NATIVE_SESSION_CONFIGURED`: engine session id, engine, model, parameters, the
//! working directory and checkout it was created with, the instructions' digest). A
//! later attempt continues that session (`session/load` on a new engine process) in
//! these cases, each only when the host also confirms that the engine advertised
//! `loadSession` and that the route, checkout and instructions are unchanged:
//!
//! - `retry_checkpoint`: the node is retried after an infrastructure interruption
//!   (the runtime's checkpoint stays the continuation prompt);
//! - `review_repair`: the node is re-executed after its own independent review
//!   requested changes (the findings are the continuation prompt);
//! - `interrupted_review`: the coordinator authorized continuing the very same
//!   unfinished independent review, with the original file binding;
//! - `same_role_node`: the next node of the same task revision overlaps the paths of
//!   a node the session just completed and the session's context is small;
//! - `dependency_node`: the previous holder of a completed node this node depends on,
//!   in any earlier or the same plan revision;
//! - `required_report_node`: the holder of the completed node whose report this node
//!   must read (`required_reports`);
//! - `prior_revision_node`: the holder of the same node id, else of a node of the same
//!   role, completed in the latest earlier plan revision that has one.
//!
//! The four node kinds share one gate: the saved session's context must be small
//! (reported by the engine, or, when the engine reported none and the route's catalogue
//! entry carries a context window, estimated from the delivered bytes and the turns it
//! took) and must leave room for the new brief inside the window. Every candidate that
//! passes is offered, most recently configured first ([`Lookup::candidates`]); the host
//! continues the first one whose route, checkout, role and stable instructions match the
//! attempt, so a newer session on another route no longer hides an older matching one.
//!
//! A related session the gate refuses only for its size is kept as
//! [`Lookup::oversized`]. The host does not load it: the attempt starts a fresh
//! session seeded with a compact handoff ([`SEED_COMPACT_HANDOFF`], built by
//! `recovery_context::compact_handoff`) instead of the full capsule, for every engine.
//! The same seed applies when a related session exists but cannot be continued (a
//! changed route, checkout, role or instructions, or a refused load).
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
mod review;

pub const CONFIGURED: &str = "NATIVE_SESSION_CONFIGURED";
pub const CLAIMED: &str = "NATIVE_SESSION_RESUME_CLAIMED";
pub const PATH: &str = "NATIVE_SESSION_PATH";
/// The `seed` of a fresh `NATIVE_SESSION_PATH` whose first capsule is the compact
/// handoff of a related earlier session instead of the full capsule.
pub const SEED_COMPACT_HANDOFF: &str = "compact_handoff";
/// The reported tokens of a session's latest turn above which the next node does
/// not continue it: a long context is re-read at every call, so a fresh session
/// with the brief is cheaper than carrying it.
pub const CONTEXT_LIMIT_TOKENS: u64 = 120_000;
/// What the new brief, capsule and instructions are assumed to add to a continued
/// session when sizing it against the route's window (the brief is composed after the
/// session opens).
pub const BRIEF_ALLOWANCE_TOKENS: u64 = 12_000;
/// When the context is estimated (the engine sent no occupancy), a session's first
/// turn counts this much besides the delivered text: the engine's own prompt and the
/// first turn's tool output. Stored usage (7,178 reported turns): the first turn's
/// uncached input plus output has a median of 69,800 tokens against a median of
/// 13,700 delivered tokens.
pub const ESTIMATED_FIRST_TURN_TOKENS: u64 = 56_000;
/// Each later recorded turn counts this much: the median growth of the later turns of
/// the same stored usage (uncached input plus output: median 10,900, mean 21,000).
pub const ESTIMATED_TURN_TOKENS: u64 = 11_000;
/// The share of a catalogue window kept free (a fifth) when sizing a continued session.
pub const WINDOW_MARGIN_DIVISOR: u64 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    RetryCheckpoint,
    ReviewRepair,
    InterruptedReview,
    SameRoleNode,
    DependencyNode,
    RequiredReportNode,
    PriorRevisionNode,
}
impl Kind {
    /// A continuation for a different node, which therefore passes the context gate.
    fn new_node(self) -> bool {
        !matches!(
            self,
            Kind::RetryCheckpoint | Kind::ReviewRepair | Kind::InterruptedReview
        )
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::RetryCheckpoint => "retry_checkpoint",
            Kind::ReviewRepair => "review_repair",
            Kind::InterruptedReview => "interrupted_review",
            Kind::SameRoleNode => "same_role_node",
            Kind::DependencyNode => "dependency_node",
            Kind::RequiredReportNode => "required_report_node",
            Kind::PriorRevisionNode => "prior_revision_node",
        }
    }
    /// The runtime's note placed in the brief of a continued session.
    pub fn note(self) -> &'static str {
        match self {
            Kind::RetryCheckpoint => "Your earlier engine session for this assignment is continued after an interruption. The recorded checkpoint in this brief is authoritative for what already ran.",
            Kind::ReviewRepair => "Your earlier engine session for this node is continued so you can repair it. The review findings in this brief are authoritative.",
            Kind::InterruptedReview => "Continue the interrupted independent review using the current packet. Check recorded outcomes before repeating work. Read the required files on this channel and submit the review here.",
            Kind::SameRoleNode => "Your earlier engine session is continued for a new node whose paths overlap your last one. Only this brief's assignment is current; the earlier node's work is finished.",
            Kind::DependencyNode => "Your earlier engine session is continued for a node that depends on the node you just completed. Only this brief's assignment is current; the earlier node's work is finished and its report is the record.",
            Kind::RequiredReportNode => "Your earlier engine session is continued for a node that must read the report of the node you completed. Only this brief's assignment is current; the earlier node's work is finished.",
            Kind::PriorRevisionNode => "Your earlier engine session is continued for the same or a like node of a newer plan revision. Only this brief's assignment and plan revision are current; earlier plan revisions are history.",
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
    /// The digest of the instructions without the node's competency modules (plan data
    /// that differs between nodes); `None` for sessions recorded before it existed.
    pub stable_instructions_sha256: Option<String>,
    /// The session's context in tokens when it was offered, and whether the engine
    /// reported it (`reported`) or the runtime estimated it (`estimated`). `None` for
    /// the continuations that do not size the session.
    pub context_tokens: Option<u64>,
    pub context_basis: Option<&'static str>,
}
#[derive(Debug, Default)]
pub struct Lookup {
    /// The most recently configured candidate (the first of `candidates`).
    pub candidate: Option<Candidate>,
    /// Every candidate that passed, most recently configured first.
    pub candidates: Vec<Candidate>,
    /// Why a possible continuation was not offered (`None` when none was possible).
    pub skipped: Option<&'static str>,
    /// The most recently configured related session refused only because its context
    /// is too large: the source of a compact handoff for the fresh session.
    pub oversized: Option<Candidate>,
}
impl Lookup {
    fn one(candidate: Candidate) -> Self {
        Lookup {
            candidate: Some(candidate.clone()),
            candidates: vec![candidate],
            skipped: None,
            oversized: None,
        }
    }
    fn skip(why: &'static str) -> Self {
        Lookup {
            skipped: Some(why),
            ..Default::default()
        }
    }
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
        stable_instructions_sha256: configured["stable_instructions_sha256"]
            .as_str()
            .map(str::to_owned),
        context_tokens: None,
        context_basis: None,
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

/// The key of `usage_records.tokens_json` that carries the engine's own context
/// occupancy (the `used` of its last `usage_update`) and the window it reported.
const OCCUPANCY_USED: &str = "contextUsed";
const OCCUPANCY_SIZE: &str = "contextSize";

/// The `(used, size)` of an ACP `usage_update`: how many tokens the engine's last
/// model request held, against the window it reports. `None` for any other update or
/// a malformed one.
pub fn occupancy_of(update: &Value) -> Option<(u64, u64)> {
    if update["sessionUpdate"] != "usage_update" {
        return None;
    }
    let used = update["used"].as_u64()?;
    let size = update["size"].as_u64().unwrap_or(0);
    // ACP numbers cross JSON interfaces implemented with JS numbers.
    (used <= 9_007_199_254_740_991 && size <= 9_007_199_254_740_991).then_some((used, size))
}

/// Add a turn's occupancy to the `tokens_json` stored with its usage record.
pub fn record_occupancy(tokens: &mut Value, used: u64, size: u64) {
    if !tokens.is_object() {
        *tokens = json!({});
    }
    tokens[OCCUPANCY_USED] = json!(used);
    if size > 0 {
        tokens[OCCUPANCY_SIZE] = json!(size);
    }
}

/// The session's context as its engine last reported it: the `used` tokens held by
/// the last model request of the newest turn that carried a `usage_update`, and the
/// engine's `size` window when it gave one. The turn totals of the prompt reply are
/// never used: they add every model request of the turn, so one context counted at
/// each request (`cachedReadTokens`) is many times its occupancy.
fn reported_context(
    db: &Connection,
    task: &str,
    session: &str,
) -> CoreResult<Option<(u64, Option<u64>)>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT tokens_json FROM usage_records WHERE task_id=? AND engine_session_ref LIKE ?
             AND json_extract(tokens_json,'$.contextUsed') IS NOT NULL
             ORDER BY created_at DESC,rowid DESC LIMIT 1",
            (task, format!("%:{session}")),
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let tokens: Value = serde_json::from_str(&raw)?;
    Ok(tokens[OCCUPANCY_USED]
        .as_u64()
        .map(|used| (used, tokens[OCCUPANCY_SIZE].as_u64().filter(|s| *s > 0))))
}

/// The saved session `assignment` (a running execution or review assignment) may continue, if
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
        return review::find(db, task, assignment);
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
            return Ok(Lookup::skip("no_predecessor"));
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
            return Ok(Lookup::skip("quality_failure"));
        };
        let previous = if kind == Kind::RetryCheckpoint {
            checkpoint_holder(db, task, &node, revision, assignment, previous)?
        } else {
            previous.to_owned()
        };
        return holder(
            db,
            task,
            &previous,
            kind,
            Gate {
                window: None,
                estimate: false,
            },
        );
    }
    let scope: Vec<String> = serde_json::from_str(&scope).unwrap_or_default();
    let window = catalogue_window(db, task, assignment)?;
    let gate = Gate {
        window,
        estimate: window.is_some(),
    };
    let mut skipped = None;
    let mut passed: Vec<(i64, Candidate)> = Vec::new();
    let mut oversized: Option<(i64, Candidate)> = None;
    for (done, kind) in node_sources(db, task, revision, &node, &scope, assignment)? {
        let Some((id, _)) = configured_by(db, task, &done)? else {
            continue;
        };
        let found = holder(db, task, &done, kind, gate)?;
        match found.candidate {
            Some(candidate) => passed.push((id, candidate)),
            None => {
                skipped = skipped.or(found.skipped);
                if let Some(big) = found.oversized {
                    if oversized.as_ref().is_none_or(|(best, _)| id > *best) {
                        oversized = Some((id, big));
                    }
                }
            }
        }
    }
    // Newest configuration first; a session reached through two relations is offered once.
    passed.sort_by(|a, b| b.0.cmp(&a.0));
    passed.dedup_by(|a, b| a.1.session == b.1.session);
    let candidates: Vec<Candidate> = passed.into_iter().map(|(_, c)| c).collect();
    Ok(Lookup {
        candidate: candidates.first().cloned(),
        skipped: if candidates.is_empty() { skipped } else { None },
        candidates,
        oversized: oversized.map(|(_, c)| c),
    })
}

/// The assignment whose saved session an infrastructure retry continues: the retried
/// predecessor, or, when that predecessor never configured a session (its start was
/// cut short, for example by a service restart), the predecessor it was itself retried
/// from after an infrastructure ending, and so on. An attempt without a session changed
/// nothing a saved session saw, so the earlier session is still the checkpoint.
fn checkpoint_holder(
    db: &Connection,
    task: &str,
    node: &str,
    revision: i64,
    assignment: &str,
    previous: &str,
) -> CoreResult<String> {
    let retries = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED' AND actor='runtime'
             AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=? ORDER BY id DESC",
        )?
        .query_map((task, node, revision), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut holder = previous.to_owned();
    // The newest retry named `previous`; each earlier one named its predecessor.
    for raw in retries.iter().skip(1) {
        if configured_by(db, task, &holder)?.is_some() {
            break;
        }
        let earlier: Value = serde_json::from_str(raw)?;
        let Some(before) = earlier["previous_assignment"]
            .as_str()
            .filter(|p| *p != assignment && *p != holder)
        else {
            break;
        };
        if earlier["reason"] == "node_review_changes_requested"
            || !earlier["failure_class"]
                .as_str()
                .is_some_and(infrastructure_class)
        {
            break;
        }
        holder = before.to_owned();
    }
    Ok(holder)
}

/// The earlier assignments whose session a new node could continue, with the reason
/// each is related to it, strongest relation first (an assignment appears once).
fn node_sources(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    scope: &[String],
    assignment: &str,
) -> CoreResult<Vec<(String, Kind)>> {
    let (role, deps): (Option<String>, Option<String>) = db.query_row(
        "SELECT role,dependencies_json FROM runtime_nodes
         WHERE task_id=? AND revision=? AND node_id=? AND stage='execution'",
        (task, revision, node),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let deps: Vec<String> = deps
        .and_then(|d| serde_json::from_str(&d).ok())
        .unwrap_or_default();
    let mut out: Vec<(String, Kind)> = Vec::new();
    let mut add = |assignment_ref: String, kind: Kind| {
        if assignment_ref != assignment && !out.iter().any(|(a, _)| *a == assignment_ref) {
            out.push((assignment_ref, kind));
        }
    };
    // The latest completed execution holder of each dependency, in any revision of the
    // task up to this one: a replan keeps its finished nodes, which hold the sessions.
    for dependency in &deps {
        let done: Option<String> = db
            .query_row(
                "SELECT assignment_ref FROM runtime_nodes
                 WHERE task_id=? AND revision<=? AND node_id=? AND stage='execution'
                   AND status='completed' AND assignment_ref IS NOT NULL
                 ORDER BY revision DESC LIMIT 1",
                (task, revision, dependency),
                |r| r.get(0),
            )
            .optional()?;
        if let Some(done) = done {
            add(done, Kind::DependencyNode);
        }
    }
    // The node whose report this node must read, when it is not a dependency edge
    // (an exact report id of an earlier node).
    for entry in crate::required_reports::selected(db, task, node).unwrap_or_default() {
        let Some(report) = entry["report_id"].as_str() else {
            continue;
        };
        let producer: Option<String> = db
            .query_row(
                "SELECT assignment_ref FROM runtime_nodes
                 WHERE task_id=? AND stage='execution' AND status='completed'
                   AND assignment_ref IS NOT NULL
                   AND json_extract(result_json,'$.report_ref')=?
                 ORDER BY revision DESC LIMIT 1",
                (task, report),
                |r| r.get(0),
            )
            .optional()?;
        if let Some(done) = producer {
            add(done, Kind::RequiredReportNode);
        }
    }
    // The same node id in an earlier revision, else the nodes of the same role in the
    // latest earlier revision that completed one.
    let same: Option<String> = db
        .query_row(
            "SELECT assignment_ref FROM runtime_nodes
             WHERE task_id=? AND revision<? AND node_id=? AND stage='execution'
               AND status='completed' AND assignment_ref IS NOT NULL
             ORDER BY revision DESC LIMIT 1",
            (task, revision, node),
            |r| r.get(0),
        )
        .optional()?;
    if let Some(done) = same {
        add(done, Kind::PriorRevisionNode);
    } else if let Some(role) = role.as_deref() {
        let mut statement = db.prepare(
            "SELECT assignment_ref FROM runtime_nodes
             WHERE task_id=?1 AND stage='execution' AND status='completed' AND assignment_ref IS NOT NULL
               AND role=?2 AND revision=(SELECT max(revision) FROM runtime_nodes
                 WHERE task_id=?1 AND revision<?3 AND stage='execution' AND status='completed'
                   AND assignment_ref IS NOT NULL AND role=?2)
             ORDER BY rowid DESC LIMIT 8",
        )?;
        let rows = statement
            .query_map((task, role, revision), |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for done in rows {
            add(done, Kind::PriorRevisionNode);
        }
    }
    // Completed nodes of this revision whose paths overlap this node's.
    let mut statement = db.prepare(
        "SELECT assignment_ref,coalesce(scope_json,'[]') FROM runtime_nodes
         WHERE task_id=? AND revision=? AND stage='execution' AND status='completed'
           AND node_id!=? AND assignment_ref IS NOT NULL",
    )?;
    let overlapping = statement
        .query_map((task, revision, node), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (done, done_scope) in overlapping {
        let done_scope: Vec<String> = serde_json::from_str(&done_scope).unwrap_or_default();
        if paths_overlap(scope, &done_scope) {
            add(done, Kind::SameRoleNode);
        }
    }
    Ok(out)
}

/// The window the route the assignment was dispatched on reports in the model
/// catalogue (`context_window_tokens`, recorded with its route decision).
fn catalogue_window(db: &Connection, task: &str, assignment: &str) -> CoreResult<Option<u64>> {
    let raw: Option<Option<i64>> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.decision.context_window_tokens') FROM runtime_events
             WHERE task_id=? AND type='NATIVE_ROUTE_SELECTED' AND json_extract(payload_json,'$.assignment_ref')=?
             ORDER BY id DESC LIMIT 1",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .flatten()
        .and_then(|w| u64::try_from(w).ok())
        .filter(|w| *w > 0))
}

/// The saved sessions the assignment's node could continue, whatever the route, so
/// route selection can prefer a route that matches one. The same relations and
/// checks as [`find_tx`], made before the node has a route: a session whose size the
/// engine did not report carries its estimate and [`fits_window`] decides against
/// each candidate route's own window.
pub fn warm_routes_tx(db: &Connection, task: &str, assignment: &str) -> CoreResult<Vec<Candidate>> {
    // A retried or repaired node continues its own predecessor's session, if any.
    if let Some(candidate) = find_tx(db, task, assignment)?
        .candidate
        .filter(|c| !c.kind.new_node())
    {
        return Ok(vec![candidate]);
    }
    let current: Option<(i64, String, String)> = db
        .query_row(
            "SELECT revision,node_id,coalesce(scope_json,'[]') FROM runtime_nodes
             WHERE task_id=? AND assignment_ref=? AND stage='execution'",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((revision, node, scope)) = current else {
        return Ok(Vec::new());
    };
    let scope: Vec<String> = serde_json::from_str(&scope).unwrap_or_default();
    let gate = Gate {
        window: None,
        estimate: true,
    };
    let mut found = Vec::new();
    for (done, kind) in node_sources(db, task, revision, &node, &scope, assignment)? {
        if configured_by(db, task, &done)?.is_none() {
            continue;
        }
        if let Some(candidate) = holder(db, task, &done, kind, gate)?.candidate {
            found.push(candidate);
        }
    }
    Ok(found)
}

/// A session's size when the engine reported none: the delivered instructions, capsule
/// and briefs of its attempts (four bytes a token) plus an allowance for each turn's
/// tool output. `None` when nothing was recorded for it.
fn estimated_context(db: &Connection, task: &str, session: &str) -> CoreResult<Option<u64>> {
    let (turns, attempts): (i64, Option<String>) = db.query_row(
        "SELECT count(*),json_group_array(DISTINCT attempt_id) FROM usage_records
         WHERE task_id=? AND engine_session_ref LIKE ?",
        (task, format!("%:{session}")),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if turns == 0 {
        return Ok(None);
    }
    let bytes: i64 = db.query_row(
        "SELECT coalesce(sum(coalesce(json_extract(payload_json,'$.instructions.bytes'),0)
            +coalesce(json_extract(payload_json,'$.capsule.bytes'),0)
            +coalesce(json_extract(payload_json,'$.brief.bytes'),0)),0)
         FROM runtime_events WHERE task_id=? AND type='NATIVE_ATTEMPT_DELIVERY'
           AND json_extract(payload_json,'$.attempt') IN (SELECT value FROM json_each(?))",
        (task, attempts.unwrap_or_else(|| "[]".into())),
        |r| r.get(0),
    )?;
    Ok(Some(
        u64::try_from(bytes).unwrap_or(0) / 4
            + ESTIMATED_FIRST_TURN_TOKENS
            + u64::try_from(turns - 1).unwrap_or(0) * ESTIMATED_TURN_TOKENS,
    ))
}

/// Whether a session may carry a new node: small enough to be worth re-reading and,
/// with a catalogue window, small enough to leave room for the new brief.
fn context_gate(
    db: &Connection,
    task: &str,
    session: &str,
    gate: Gate,
) -> CoreResult<Result<(u64, &'static str), &'static str>> {
    let mut window = gate.window;
    let (used, basis) = match reported_context(db, task, session)? {
        Some((used, size)) => {
            // The engine's own window is the one the session runs against.
            window = size.or(window);
            (used, "reported")
        }
        // Without a figure from the engine only the route's own window lets the
        // runtime size the session.
        None if gate.estimate => match estimated_context(db, task, session)? {
            Some(total) => (total, "estimated"),
            None => return Ok(Err("context_unknown")),
        },
        None => return Ok(Err("context_unknown")),
    };
    if used > CONTEXT_LIMIT_TOKENS {
        return Ok(Err("context_too_large"));
    }
    if window.is_some_and(|w| !fits_window(used, w)) {
        return Ok(Err("context_too_large"));
    }
    Ok(Ok((used, basis)))
}

/// Whether a session of `used` tokens leaves room in `window` for the new brief and a
/// fifth of the window kept free.
pub fn fits_window(used: u64, window: u64) -> bool {
    used + BRIEF_ALLOWANCE_TOKENS + window / WINDOW_MARGIN_DIVISOR <= window
}

/// The largest context (in tokens) a session may hold for a later node to continue
/// it: [`CONTEXT_LIMIT_TOKENS`], lowered by [`fits_window`] when the window is known.
/// Shown to the model so a fresh session for its next node is not a surprise.
pub fn continuation_gate(window: Option<u64>) -> u64 {
    match window {
        Some(window) => CONTEXT_LIMIT_TOKENS
            .min(window.saturating_sub(BRIEF_ALLOWANCE_TOKENS + window / WINDOW_MARGIN_DIVISOR)),
        None => CONTEXT_LIMIT_TOKENS,
    }
}

/// What the context gate may use: the route's catalogue window, and whether a size
/// the engine did not report may be estimated (with a window to size it against, or
/// when route selection sizes it per route afterwards).
#[derive(Clone, Copy)]
struct Gate {
    window: Option<u64>,
    estimate: bool,
}

fn holder(
    db: &Connection,
    task: &str,
    previous: &str,
    kind: Kind,
    gate: Gate,
) -> CoreResult<Lookup> {
    let skip = |why| Ok(Lookup::skip(why));
    let Some((_, configured)) = configured_by(db, task, previous)? else {
        return skip("no_saved_session");
    };
    let Some(mut candidate) = candidate_from(kind, previous, &configured) else {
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
    if kind.new_node() {
        match context_gate(db, task, &candidate.session, gate)? {
            Ok((used, basis)) => {
                candidate.context_tokens = Some(used);
                candidate.context_basis = Some(basis);
            }
            Err(why) => {
                return Ok(Lookup {
                    oversized: (why == "context_too_large").then_some(candidate),
                    ..Lookup::skip(why)
                })
            }
        }
    }
    Ok(Lookup::one(candidate))
}

/// Claim `candidate` for `assignment` (once per holder), in the caller's transaction.
/// `false` when another attempt already claimed it or its holder changed.
pub fn claim_tx(
    db: &Connection,
    task: &str,
    assignment: &str,
    candidate: &Candidate,
) -> CoreResult<bool> {
    let window = catalogue_window(db, task, assignment)?;
    let gate = Gate {
        window,
        estimate: window.is_some(),
    };
    if candidate.kind == Kind::InterruptedReview {
        if review::find(db, task, assignment)?.candidate.as_ref() != Some(candidate)
            || !review::same_connection(db, task, assignment, candidate)?
        {
            return Ok(false);
        }
    } else {
        let again = holder(db, task, &candidate.holder_assignment, candidate.kind, gate)?;
        if again.candidate.as_ref().map(|c| &c.session) != Some(&candidate.session) {
            return Ok(false);
        }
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
