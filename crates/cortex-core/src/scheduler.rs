//! Dependency selection, native scope/retry policy and durable engine capacity.
//! Adapter policy can restrict native claims, never bypass them. No engine is
//! launched here, and a timeout never releases a reservation.
use crate::{
    error::refuse,
    lifecycle::event_tx,
    ownership::{self, OwnerEpoch},
    CoreError, CoreResult, Store,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
pub mod policy;
pub mod retry;
#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub stage: String,
    pub status: String,
    pub dependencies: Vec<String>,
}
pub fn role_kind(role: &str) -> &'static str {
    match role.trim_start_matches("worker-") {
        "accessibility-auditor" | "security-auditor" | "code-reviewer" => "review",
        "architect" | "database-architect" | "ux-designer" => "design",
        "senior-consultant" => "consultation",
        "accessibility-fixer" | "frontend-dev" | "mobile-dev" => "implementation_frontend",
        "devops-engineer" => "operations",
        "explorer" => "investigation",
        "technical-writer" => "writing",
        "planner" => "planning",
        "qa-engineer" | "build-verification" => "testing",
        "debugger" | "performance-engineer" => "debugging",
        _ => "implementation_backend",
    }
}

/// Classify actual work using the retained plan and stable role defaults.
pub fn node_classification<'a>(role: &str, node: &'a Value) -> (&'a str, &'a str) {
    let kind = match role.trim_start_matches("worker-") {
        "code-reviewer" => "review",
        "senior-consultant" => "consultation",
        _ => node["work_kind"].as_str().unwrap_or(role_kind(role)),
    };
    (kind, node["complexity"].as_str().unwrap_or("normal"))
}

/// Stable longest-remaining-chain first. Cycles/unknown dependencies fail closed.
///
/// The returned order is a scheduler hint only. The coordinator's plan remains
/// authoritative for node identity, dependencies, scope and role. Runtime
/// admission still applies capacity, ownership and write-conflict checks before
/// any node is claimed.
pub fn dependency_ready(nodes: &[Node], stage: &str) -> CoreResult<Vec<String>> {
    dependency_ready_with_durations(nodes, stage, &BTreeMap::new())
}

fn dependency_ready_with_durations(
    nodes: &[Node],
    stage: &str,
    estimates: &BTreeMap<String, u64>,
) -> CoreResult<Vec<String>> {
    let map: BTreeMap<_, _> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    // The coordinator's plan is capped at MAX_NODES external steps. Runtime
    // review, consultation and rework nodes are internal graph bookkeeping and
    // must fit alongside that plan without making a valid 64-step plan fail.
    let external = nodes.iter().filter(|n| !n.id.starts_with('_')).count();
    if map.len() != nodes.len() || external > crate::lifecycle::MAX_NODES {
        return refuse("invalid_plan_graph");
    }
    let mut depth = BTreeMap::new();
    fn visit<'a>(
        id: &'a str,
        map: &BTreeMap<&'a str, &'a Node>,
        stack: &mut BTreeSet<&'a str>,
        depth: &mut BTreeMap<&'a str, usize>,
    ) -> CoreResult<usize> {
        if let Some(n) = depth.get(id) {
            return Ok(*n);
        }
        if !stack.insert(id) {
            return refuse("dependency_cycle");
        }
        for dep in &map[id].dependencies {
            if !map.contains_key(dep.as_str()) {
                return refuse("unknown_dependency");
            }
            visit(dep, map, stack, depth)?;
        }
        stack.remove(id);
        // Validate dependencies here; compute downstream priority separately.
        depth.insert(id, 1);
        Ok(1)
    }
    for n in nodes {
        visit(&n.id, &map, &mut BTreeSet::new(), &mut depth)?;
    }
    fn remaining(
        node: &Node,
        nodes: &[Node],
        memo: &mut BTreeMap<String, u64>,
        estimates: &BTreeMap<String, u64>,
        fallback: Option<u64>,
    ) -> u64 {
        if let Some(n) = memo.get(&node.id) {
            return *n;
        }
        let value = if fallback.is_some() && !unfinished(node) {
            0
        } else {
            let own = estimates.get(&node.id).copied().or(fallback).unwrap_or(1);
            let tail = nodes
                .iter()
                .filter(|n| n.dependencies.contains(&node.id))
                .map(|n| remaining(n, nodes, memo, estimates, fallback))
                .max()
                .unwrap_or(0);
            own.saturating_add(tail)
        };
        memo.insert(node.id.clone(), value);
        value
    }
    let fallback = median(estimates.values().copied().collect());
    let mut priority = BTreeMap::new();
    for n in nodes {
        remaining(n, nodes, &mut priority, estimates, fallback);
    }
    let completed: BTreeSet<_> = nodes
        .iter()
        .filter(|n| n.status == "completed")
        .map(|n| &n.id)
        .collect();
    let mut ready: Vec<_> = nodes
        .iter()
        .filter(|n| {
            n.status == "pending"
                && n.stage == stage
                && n.dependencies.iter().all(|d| completed.contains(d))
        })
        .collect();
    ready.sort_by_key(|n| std::cmp::Reverse(priority[&n.id]));
    Ok(ready.iter().map(|n| n.id.clone()).collect())
}
pub(crate) fn revision_nodes(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Vec<(Node, String)>> {
    let rows=db.prepare("SELECT node_id,stage,status,dependencies_json,role FROM runtime_nodes WHERE task_id=? AND revision=? ORDER BY rowid")?
            .query_map((task,revision),|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?)))?.collect::<Result<Vec<_>,_>>()?;
    rows.into_iter()
        .map(|(id, stage, status, deps, role)| {
            Ok((
                Node {
                    id,
                    stage,
                    status,
                    dependencies: serde_json::from_str(&deps)?,
                },
                role,
            ))
        })
        .collect()
}
/// The current graph before adapter, checkout and retry admission. Timed nodes
/// stay ready here so a sleeping driver can retain their wake-up deadline.
pub(crate) struct ReadyGraph {
    pub(crate) nodes: Vec<Node>,
    pub(crate) ready: Vec<String>,
    pub(crate) held: BTreeSet<String>,
    pub(crate) held_ready: bool,
    conflict_node: Option<String>,
}

pub(crate) fn ready_graph(
    db: &Connection,
    task: &str,
    revision: i64,
    stage: &str,
) -> CoreResult<ReadyGraph> {
    phase_graph(
        db,
        task,
        revision,
        stage,
        revision_nodes(db, task, revision)?,
        &BTreeMap::new(),
    )
}

fn phase_graph(
    db: &Connection,
    task: &str,
    revision: i64,
    stage: &str,
    rows: Vec<(Node, String)>,
    estimates: &BTreeMap<String, u64>,
) -> CoreResult<ReadyGraph> {
    use crate::lifecycle::{outcome_review, waits::dependency};
    let mut nodes: Vec<_> = rows.into_iter().map(|(node, _)| node).collect();
    dependency::apply_edges(db, task, revision, &mut nodes)?;
    let held: BTreeSet<_> = dependency::awaiting_decision(db, task, revision)?
        .into_iter()
        .collect();
    let mut ready = dependency_ready_with_durations(&nodes, stage, estimates)?;
    if stage == "execution" {
        let mut reviews =
            dependency_ready_with_durations(&nodes, outcome_review::STAGE, estimates)?;
        reviews.append(&mut ready);
        ready = reviews;
    }
    let held_ready = ready.iter().any(|node| held.contains(node));
    ready.retain(|node| !held.contains(node));
    let conflict_node = if let Some(conflict) =
        crate::workspace::worktrees::assignments::active_conflict(db, task)?
    {
        let id = conflict["conflict_id"]
            .as_str()
            .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
        let node = crate::lifecycle::shared_conflict::designated_node(db, task, id)?;
        ready.retain(|candidate| Some(candidate) == node.as_ref());
        node
    } else {
        if stage == "execution"
            && nodes
                .iter()
                .any(|node| node.stage == "execution" && node.status == "failed")
        {
            hold_failed_scope(db, task, revision, &mut ready)?;
        }
        None
    };
    Ok(ReadyGraph {
        nodes,
        ready,
        held,
        held_ready,
        conflict_node,
    })
}

/// A failed writer may have left partial changes. Keep overlapping writers
/// and scoped reviews on this revision behind its recovery decision.
fn hold_failed_scope(
    db: &Connection,
    task: &str,
    revision: i64,
    ready: &mut Vec<String>,
) -> CoreResult<()> {
    if ready.is_empty() {
        return Ok(());
    }
    let rows = db
        .prepare(
            "SELECT node_id,role,stage,status,scope_json,assignment_ref FROM runtime_nodes
             WHERE task_id=? AND revision=? AND ((stage='execution' AND status='failed')
                OR (stage IN ('execution','outcome_review') AND status='pending'))",
        )?
        .query_map((task, revision), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut failed_scope = Vec::new();
    let mut candidates = Vec::new();
    for (node, role, stage, status, scope, assignment) in rows {
        if status != "failed" && !ready.contains(&node) {
            continue;
        }
        let scoped_review = stage == crate::lifecycle::outcome_review::STAGE;
        if !scoped_review && policy::node_read_only(db, task, revision, &node, &role, &stage)? {
            continue;
        }
        let scope = policy::effective_scope_tx(db, task, assignment.as_deref(), &scope)?;
        if status == "failed" {
            failed_scope.extend(scope);
        } else {
            candidates.push((node, scope));
        }
    }
    let blocked: BTreeSet<_> = candidates
        .into_iter()
        .filter_map(|(node, scope)| {
            scope
                .iter()
                .any(|path| failed_scope.iter().any(|failed| policy::overlaps(path, failed)))
                .then_some(node)
        })
        .collect();
    ready.retain(|node| !blocked.contains(node));
    Ok(())
}

fn unfinished(node: &Node) -> bool {
    matches!(node.status.as_str(), "pending" | "running")
}

fn median(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    let middle = values.len() / 2;
    let upper = *values.get(middle)?;
    let lower = values[(values.len() - 1) / 2];
    Some(lower + (upper - lower) / 2)
}

fn measured_duration(
    db: &Connection,
    role: &str,
    kind: &str,
    complexity: &str,
) -> CoreResult<Option<u64>> {
    const SAMPLES: usize = 16;
    Ok(median(crate::observability::recent_node_durations(
        db, role, kind, complexity, SAMPLES,
    )?)
    .map(|ms| ms.max(1)))
}

/// The observed duration estimate of a node in the current retained revision.
pub fn node_duration(db: &Connection, task: &str, node: &str) -> CoreResult<Option<u64>> {
    let row = db
        .query_row(
            "SELECT n.role,t.plan_json FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.revision=t.revision AND n.node_id=?",
            (task, node),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let Some((role, plan)) = row else {
        return Ok(None);
    };
    let plan: Value = serde_json::from_str(plan.as_deref().unwrap_or("{}"))?;
    let routing = crate::lifecycle::plan::node_routing(&plan, node);
    let (kind, complexity) = node_classification(&role, &routing);
    measured_duration(db, &role, kind, complexity)
}

fn duration_estimates(
    db: &Connection,
    nodes: &[(Node, String)],
    plan: &Value,
) -> CoreResult<BTreeMap<String, u64>> {
    let mut classes = BTreeMap::new();
    let mut estimates = BTreeMap::new();
    for (node, role) in nodes.iter().filter(|(node, _)| unfinished(node)) {
        let routing = crate::lifecycle::plan::node_routing(plan, &node.id);
        let (kind, complexity) = node_classification(role, &routing);
        let key = (role, kind.to_owned(), complexity.to_owned());
        let estimate = match classes.get(&key) {
            Some(estimate) => *estimate,
            None => {
                let estimate = measured_duration(db, role, kind, complexity)?;
                classes.insert(key, estimate);
                estimate
            }
        };
        if let Some(ms) = estimate {
            estimates.insert(node.id.clone(), ms);
        }
    }
    Ok(estimates)
}

fn configured_worker_limit(setting: Option<&str>) -> Option<i64> {
    setting
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.clamp(1, i64::MAX as u64) as i64)
}

fn worker_limit() -> i64 {
    configured_worker_limit(std::env::var("CORTEX_WORKER_LIMIT").ok().as_deref())
        .unwrap_or(i64::MAX)
}

/// Additional adapter restrictions, checked in the same transaction after the
/// mandatory NativePolicy. Returning true never bypasses native policy.
pub trait SchedulingPolicy {
    fn may_claim(&self, db: &Transaction<'_>, task: &str, node: &str) -> CoreResult<bool>;

    fn supports_assignment_worktrees(&self) -> bool {
        false
    }

    fn supports_review_worktrees(&self) -> bool {
        false
    }

    fn supports_shared_file_proposals(&self) -> bool {
        false
    }
}
pub fn claim_ready(
    store: &Store,
    task: &str,
    owner: &OwnerEpoch,
    channel: &str,
    policy: &dyn SchedulingPolicy,
) -> CoreResult<Vec<String>> {
    store.write(|db| claim_ready_tx(db, task, owner, channel, policy))
}
/// Native claims may be submitted to StoreExecutor::write without reopening
/// a store or running SQLite on an async reactor.
pub fn claim_ready_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    channel: &str,
    policy: &dyn SchedulingPolicy,
) -> CoreResult<Vec<String>> {
    Ok(claim_ready_batch_tx(db, task, owner, channel, policy)?.assignments)
}

#[derive(Default)]
pub struct ClaimBatch {
    pub assignments: Vec<String>,
    pub measured_priority: bool,
}

enum BookingCheckout {
    Canonical,
    Review(policy::ReviewSnapshot),
    Assignment {
        shared_peer: Option<String>,
        ordinary_isolation: bool,
        dirty_batch: Option<String>,
    },
}

struct BookingCheckpoint {
    predecessor: String,
    epoch: i64,
    checkpoint: Value,
}

/// One admitted node and the effects that must commit with its running state.
/// Apply it before admitting the next node, whose scope and checkout checks
/// must see this booking.
struct ClaimBooking<'a> {
    task: &'a str,
    revision: i64,
    node: &'a str,
    assignment: String,
    checkout: BookingCheckout,
    proposals: Vec<policy::SharedProposalFile>,
    retry_checkpoint: Option<BookingCheckpoint>,
}

impl ClaimBooking<'_> {
    fn assignment_ref(task: &str, channel: &str, revision: i64, node: &str, retry: i64) -> String {
        let key = format!("runtime:{revision}:{node}:{retry}");
        crate::digest(format!("{task}|{channel}|{key}").as_bytes())
    }

    fn event_payload(&self) -> Value {
        json!({"node":self.node,"assignment_ref":self.assignment,"revision":self.revision})
    }

    fn checkout_event(&self) -> Option<(&'static str, Value)> {
        match &self.checkout {
            BookingCheckout::Canonical => None,
            BookingCheckout::Review(selection) => {
                let mut payload = self.event_payload();
                if let policy::ReviewSnapshot::Retry { deferral, changed } = selection {
                    payload["retry_after_deferral"] = json!(deferral);
                    payload["input_changed"] = json!(changed);
                }
                Some(("REVIEW_WORKTREE_SELECTED", payload))
            }
            BookingCheckout::Assignment {
                shared_peer,
                ordinary_isolation,
                dirty_batch,
            } => {
                let mut payload = self.event_payload();
                payload["shared_peer_node"] = json!(shared_peer);
                payload["ordinary_isolation"] = json!(ordinary_isolation);
                payload["sprint_dirty_batch"] = json!(dirty_batch);
                Some(("ASSIGNMENT_WORKTREE_SELECTED", payload))
            }
        }
    }
}

fn book_claim_tx(db: &Transaction<'_>, booking: &ClaimBooking<'_>) -> CoreResult<()> {
    let (task, revision, node, assignment) = (
        booking.task,
        booking.revision,
        booking.node,
        &booking.assignment,
    );
    db.execute(
        "UPDATE runtime_nodes SET status='running',assignment_ref=? WHERE task_id=? AND revision=? AND node_id=?",
        (assignment, task, revision, node),
    )?;
    event_tx(db, task, "ASSIGNMENT_CREATED", booking.event_payload())?;
    if let Some((kind, payload)) = booking.checkout_event() {
        event_tx(db, task, kind, payload)?;
    }
    if !booking.proposals.is_empty() {
        policy::retain_proposal_scope(db, task, revision, node, assignment, &booking.proposals)?;
    }
    policy::peer_yield::claimed_tx(db, task, node, assignment)?;
    if let Some(retry) = &booking.retry_checkpoint {
        crate::workspace::worktrees::assignments::rebind_checkpoint(
            db,
            task,
            revision,
            node,
            &retry.predecessor,
            assignment,
            retry.epoch,
            &retry.checkpoint,
        )?;
    }
    crate::lifecycle::waits::dependency::consume(db, task, revision, node, assignment)?;
    crate::lifecycle::waits::external_job_watch::consume(db, task, revision, node, assignment)
}

/// Optional ordering hints submitted by the coordinator. A lower value has
/// precedence. Nodes without a hint retain the scheduler's measured
/// longest-remaining-chain order.
fn coordinator_priorities(plan: &Value) -> BTreeMap<&str, i64> {
    plan["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| Some((node["id"].as_str()?, node["priority"].as_i64()?)))
        .collect()
}

/// Claim new nodes and tell the host when their dispatch needs the measured
/// priority instead of the legacy plan order.
pub fn claim_ready_batch_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    channel: &str,
    policy: &dyn SchedulingPolicy,
) -> CoreResult<ClaimBatch> {
    ownership::check_tx(db, task, owner)?;
    policy::peer_yield::reconcile_tx(db, task)?;
    policy::peer_task_wait::reconcile_tx(db, task)?;
    if policy::peer_task_wait::held(db, task)? {
        return Ok(ClaimBatch::default());
    }
    if policy::peer_yield::held(db, task)? {
        return Ok(ClaimBatch::default());
    }
    let stopped: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=?)",
        [task],
        |r| r.get(0),
    )?;
    if stopped {
        return Ok(ClaimBatch::default());
    }
    let (state, revision, plan): (String, i64, Option<String>) = db.query_row(
        "SELECT state,revision,plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let stage = match state.as_str() {
        "EXECUTING" => "execution",
        "REVIEWING" => "review",
        _ => return Ok(ClaimBatch::default()),
    };
    if stage == "execution" && crate::lifecycle::domain::coordinator_stop_pending(db, task)? {
        return Ok(ClaimBatch::default());
    }
    if stage == "execution"
        && crate::lifecycle::completion::needs_write_baseline(db, task, revision)?
    {
        return Ok(ClaimBatch::default());
    }
    let mut nodes = revision_nodes(db, task, revision)?;
    let used:i64=db.query_row("SELECT COUNT(*) FROM (
            SELECT coalesce(assignment_ref,'node:'||node_id) FROM runtime_nodes WHERE task_id=? AND revision=? AND status='running'
            UNION SELECT coalesce(p.idempotency_key,'attempt:'||r.attempt_id) FROM capacity_reservations r
            LEFT JOIN delegation_provisioning p ON p.attempt_id=r.attempt_id
            WHERE r.task_id=? AND r.kind='worker' AND r.state IN ('reserved','ambiguous'))",(task,revision,task),|r|r.get(0))?;
    let plan: Value = serde_json::from_str(plan.as_deref().unwrap_or("{}"))?;
    let limit = if stage == "execution" {
        worker_limit().min(plan["max_parallel_workers"].as_i64().unwrap_or(i64::MAX))
    } else {
        worker_limit()
    };
    let mut slots = limit.saturating_sub(used).max(0);
    if slots == 0 {
        return Ok(ClaimBatch::default());
    }
    // Stable graph ties follow the current plan. A full amendment can change
    // the order without replacing the identities of existing node rows.
    if let Some(tasks) = plan["tasks"].as_array() {
        let positions: BTreeMap<_, _> = tasks
            .iter()
            .enumerate()
            .filter_map(|(index, node)| Some((node["id"].as_str()?, index)))
            .collect();
        nodes.sort_by_key(|(node, _)| {
            positions.get(node.id.as_str()).copied().unwrap_or(usize::MAX)
        });
    }
    let estimates = duration_estimates(db, &nodes, &plan)?;
    let ReadyGraph {
        nodes,
        mut ready,
        conflict_node,
        ..
    } = phase_graph(db, task, revision, stage, nodes, &estimates)?;
    let priorities = coordinator_priorities(&plan);
    if !priorities.is_empty() {
        // Keep the protected review prefix. Within execution work, preserve
        // critical-path order for tied and unhinted nodes.
        let reviews = ready.partition_point(|id| {
            nodes.iter().any(|entry| {
                &entry.id == id && entry.stage == crate::lifecycle::outcome_review::STAGE
            })
        });
        ready[reviews..].sort_by_key(|id| priorities.get(id.as_str()).copied().unwrap_or(i64::MAX));
    }
    let mut claimed = Vec::new();
    for node in &ready {
        if slots == 0 {
            break;
        }
        if !policy.may_claim(db, task, &node)?
            || crate::workspace::worktrees::assignments::pending_dependencies(
                db, task, revision, &node,
            )?
        {
            continue;
        }
        let native = self::policy::NativePolicy::default();
        let review_checkout = if stage == "review" && policy.supports_review_worktrees() {
            self::policy::review_snapshot_selection(db, task)?
        } else {
            None
        };
        let checkout_supported = stage == "execution"
            && !nodes.iter().any(|entry| {
                &entry.id == node && entry.stage == crate::lifecycle::outcome_review::STAGE
            })
            && conflict_node.as_ref() != Some(node)
            && policy.supports_assignment_worktrees();
        let retained_checkout = stage == "execution"
            && crate::workspace::worktrees::assignments::retains_checkpoint(
                db, task, revision, node,
            )?;
        if retained_checkout && !checkout_supported {
            continue;
        }
        use crate::workspace::worktrees::assignments::sprint::{self, Admission};
        let sprint = if stage == "execution" && conflict_node.as_ref() != Some(node) {
            sprint::admission(db, task, revision, node)?
        } else {
            Admission::Ordinary
        };
        let shared_peer = if checkout_supported
            && !retained_checkout
            && matches!(sprint, Admission::Ordinary | Admission::Isolate)
        {
            crate::workspace::worktrees::assignments::shared_peer(
                db, task, revision, node, &ready, slots,
            )?
        } else {
            None
        };
        let shared_peer = if let Some(peer) = shared_peer {
            // Validate both claims against the adapter and the native policy.
            // A running peer already passed those checks at its original claim.
            let peer_running: bool = db.query_row(
                "SELECT status='running' FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                (task, revision, &peer), |row| row.get(0),
            )?;
            if native.may_claim_with_checkout(db, task, node, Some(&peer))?
                && (peer_running
                    || policy.may_claim(db, task, &peer)?
                        && native.may_claim_with_checkout(db, task, &peer, Some(node))?
                        && !crate::workspace::worktrees::assignments::pending_dependencies(
                            db, task, revision, &peer,
                        )?)
            {
                Some(peer)
            } else {
                None
            }
        } else {
            None
        };
        let mut proposals = Vec::new();
        let mut ordinary_isolation = false;
        let mut dirty_batch = None;
        let mut retry_checkpoint = None;
        let isolated = if review_checkout.is_some() {
            false
        } else if retained_checkout {
            dirty_batch = crate::workspace::worktrees::assignments::retained_dirty_batch(
                db, task, revision, node,
            )?;
            ordinary_isolation = dirty_batch.is_some();
            let allowed = if ordinary_isolation {
                native.may_claim_ordinary_isolation(db, task, node)?
            } else {
                native.may_claim_with_checkout(db, task, node, None)?
            };
            if !allowed {
                continue;
            }
            use crate::workspace::worktrees::assignments::{
                retry_checkout_checkpoint, RetryCheckout,
            };
            match retry_checkout_checkpoint(db, task, revision, node)? {
                RetryCheckout::Absent => {
                    if !crate::workspace::worktrees::assignments::checkpoint_claim_ready(
                        db, task, revision, node,
                    )? {
                        continue;
                    }
                }
                RetryCheckout::Blocked => continue,
                RetryCheckout::Ready(assignment, epoch, checkpoint) => {
                    retry_checkpoint = Some(BookingCheckpoint {
                        predecessor: assignment,
                        epoch,
                        checkpoint,
                    });
                }
            }
            true
        } else if matches!(sprint, Admission::Wait(_)) {
            continue;
        } else if matches!(sprint, Admission::Dirty(_)) {
            if sprint.blocker().is_none() && native.may_claim(db, task, node)? {
                false
            } else if checkout_supported
                && native.may_claim_ordinary_isolation(db, task, node)?
                && crate::workspace::worktrees::assignments::ordinary_batch_isolation_candidate(
                    db, task, revision, node,
                )?
            {
                dirty_batch = Some(
                    sprint::dirty_batch_id(db, task)?
                        .ok_or(CoreError::Refused("assignment_worktree_revision_changed"))?,
                );
                ordinary_isolation = true;
                true
            } else if sprint.blocker().is_none() && policy.supports_shared_file_proposals() {
                proposals = self::policy::proposal_blockers(db, task, revision, node)?;
                if proposals.is_empty()
                    || !native.may_claim_with_proposals(db, task, node, &proposals)?
                {
                    continue;
                }
                false
            } else {
                continue;
            }
        } else if matches!(sprint, Admission::Isolate) && checkout_supported {
            if !native.may_claim_with_checkout(db, task, node, shared_peer.as_deref())? {
                continue;
            }
            true
        } else if shared_peer.is_some() {
            true
        } else if native.may_claim(db, task, node)? {
            false
        } else if checkout_supported
            && matches!(sprint, Admission::Ordinary)
            && native.may_claim_ordinary_isolation(db, task, node)?
            && crate::workspace::worktrees::assignments::ordinary_isolation_candidate(
                db, task, revision, node,
            )?
        {
            ordinary_isolation = true;
            true
        } else if checkout_supported
            && matches!(sprint, Admission::Ordinary)
            && native.may_claim_with_checkout(db, task, node, None)?
            && crate::workspace::worktrees::assignments::beneficial(db, task, revision, node)?
        {
            true
        } else if stage == "execution"
            && conflict_node.as_ref() != Some(node)
            && policy.supports_shared_file_proposals()
            && matches!(sprint, Admission::Ordinary | Admission::Canonical)
        {
            proposals = self::policy::proposal_blockers(db, task, revision, node)?;
            if proposals.is_empty()
                || !native.may_claim_with_proposals(db, task, node, &proposals)?
            {
                continue;
            }
            false
        } else {
            continue;
        };
        let retry:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=?
                AND type IN ('ASSIGNMENT_RETRIED','REVIEW_EVIDENCE_RETURNED','REVIEW_WORKTREE_DEFERRED')
                AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=?",(task,&node,revision),|r|r.get(0))?;
        let checkout = if let Some(selection) = review_checkout {
            BookingCheckout::Review(selection)
        } else if isolated {
            BookingCheckout::Assignment {
                shared_peer,
                ordinary_isolation,
                dirty_batch,
            }
        } else {
            BookingCheckout::Canonical
        };
        let booking = ClaimBooking {
            task,
            revision,
            node,
            assignment: ClaimBooking::assignment_ref(task, channel, revision, node, retry),
            checkout,
            proposals,
            retry_checkpoint,
        };
        book_claim_tx(db, &booking)?;
        claimed.push(booking.assignment);
        slots -= 1;
    }
    Ok(ClaimBatch {
        assignments: claimed,
        measured_priority: !estimates.is_empty(),
    })
}
/// Replace only the already-running claim whose exact provider-refused channel
/// was revoked and reaped. Keep its slot in the task's DAG; dependencies are
/// neither re-claimed nor released. Ordinary infrastructure retry budgets do
/// not count a provider's pre-work refusal.
pub fn replace_provider_refused_claim_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
    channel: &str,
) -> CoreResult<String> {
    ownership::check_tx(db, task, owner)?;
    if crate::workspace::worktrees::assignments::selected(db, task, assignment)?
        || crate::workspace::worktrees::assignments::root_on(db, task, assignment)?.is_some()
    {
        return refuse("assignment_worktree_provider_replacement_unavailable");
    }
    let row: Option<(String, i64)> = db.query_row(
        "SELECT n.node_id,n.revision FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         JOIN trusted_channels c ON c.channel_id=p.channel_id AND c.attempt_id=p.attempt_id
         JOIN capacity_reservations r ON r.task_id=n.task_id AND r.attempt_id=p.attempt_id
         WHERE n.task_id=? AND n.assignment_ref=? AND c.channel_id=? AND c.owner_epoch=?
         AND c.task_id=n.task_id AND c.assignment_id=n.assignment_ref AND c.revoked_at IS NOT NULL
         AND p.status='terminated' AND r.state='released' AND r.release_observation='process_exited'
         AND n.revision=t.revision AND n.status='running' AND n.result_json IS NULL
         AND ((t.state='EXECUTING' AND n.stage IN ('execution','outcome_review')) OR (t.state='REVIEWING' AND n.stage='review'))
         AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=n.task_id)
         AND NOT EXISTS(SELECT 1 FROM runtime_requests q WHERE q.task_id=n.task_id AND q.actor=c.channel_id)
         AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=n.task_id AND e.type='NATIVE_PROVIDER_ROUTE_REFUSED'
           AND json_extract(e.payload_json,'$.channel_id')=c.channel_id)",
        (task, assignment, channel, owner.epoch), |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((node, revision)) = row else {
        return refuse("native_provider_retry_claim_changed");
    };
    let proposals = self::policy::proposal_scope(db, task, assignment)?;
    let replacement =
        crate::digest(format!("{task}|{assignment}|{channel}|provider_retry").as_bytes());
    db.execute(
        "UPDATE runtime_nodes SET assignment_ref=? WHERE task_id=? AND assignment_ref=?",
        (&replacement, task, assignment),
    )?;
    event_tx(
        db,
        task,
        "NATIVE_PROVIDER_RETRY_CLAIMED",
        json!({
            "previous_assignment":assignment,"assignment_ref":replacement,"channel_id":channel,
            "node":node,"revision":revision
        }),
    )?;
    event_tx(
        db,
        task,
        "ASSIGNMENT_CREATED",
        json!({"node":node,"assignment_ref":replacement,"revision":revision}),
    )?;
    if !proposals.is_empty() {
        self::policy::retain_proposal_scope(db, task, revision, &node, &replacement, &proposals)?;
    }
    // The route was already authorized and is not selected again on this retry.
    let route: Option<String> = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_ROUTE_SELECTED'
         AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
        (task, assignment), |row| row.get(0),
    ).optional()?;
    if let Some(raw) = route {
        let mut route: serde_json::Value = serde_json::from_str(&raw)?;
        route["assignment_ref"] = json!(replacement);
        event_tx(db, task, "NATIVE_ROUTE_SELECTED", route)?;
    }
    Ok(replacement)
}

pub fn submit_claim(
    executor: &crate::store::executor::StoreExecutor,
    task: String,
    owner: OwnerEpoch,
    channel: String,
) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<Vec<String>>>> {
    executor.write(move |db| {
        claim_ready_tx(
            db,
            &task,
            &owner,
            &channel,
            &self::policy::NativePolicy::default(),
        )
    })
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservationKind {
    Worker,
    Coordinator,
}
pub struct Reservation<'a> {
    pub task: &'a str,
    pub connection: &'a str,
    pub assignment: Option<&'a str>,
    pub attempt: &'a str,
    pub kind: ReservationKind,
    pub connection_limit: u16,
}
/// Capacity shared by workers of one task; ambiguous holders still occupy it.
pub fn worker_capacity_available(
    db: &Transaction<'_>,
    task: &str,
    connection: &str,
    connection_limit: u16,
) -> CoreResult<bool> {
    let (total, on_connection): (i64, i64) = db.query_row(
        "SELECT count(*),coalesce(sum(connection_id=?),0) FROM capacity_reservations
         WHERE task_id=? AND kind='worker' AND state IN ('reserved','ambiguous')",
        (connection, task),
        |v| Ok((v.get(0)?, v.get(1)?)),
    )?;
    Ok(total < worker_limit() && on_connection < i64::from(connection_limit))
}
pub fn reserve_tx(db: &Transaction<'_>, r: &Reservation<'_>) -> CoreResult<Option<String>> {
    if r.kind == ReservationKind::Worker
        && !worker_capacity_available(db, r.task, r.connection, r.connection_limit)?
    {
        return Ok(None);
    }
    let id = format!("cap_{}", uuid::Uuid::new_v4().simple());
    db.execute(
        "INSERT INTO capacity_reservations VALUES (?,?,?,?,?,?,'reserved',?,?,NULL)",
        (
            &id,
            r.connection,
            r.task,
            r.assignment,
            r.attempt,
            if r.kind == ReservationKind::Worker {
                "worker"
            } else {
                "coordinator"
            },
            crate::now(),
            crate::now(),
        ),
    )?;
    Ok(Some(id))
}
pub fn settle_tx(
    db: &Transaction<'_>,
    reservation: &str,
    observed: crate::ports::ProcessObservation,
) -> CoreResult<bool> {
    let (state, observation) = match observed {
        crate::ports::ProcessObservation::ConfirmedExited => ("released", "process_exited"),
        crate::ports::ProcessObservation::Unknown => ("ambiguous", "termination_unconfirmed"),
        crate::ports::ProcessObservation::Alive => return Ok(false),
    };
    Ok(db.execute(
        "UPDATE capacity_reservations SET state=?,updated_at=?,release_observation=?
        WHERE reservation_id=? AND state IN ('reserved','ambiguous')",
        (state, crate::now(), observation, reservation),
    )? == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn booking_preserves_claim_identity_and_checkout_event_fields() {
        let assignment = crate::digest(b"task|native-host|runtime:7:node:2");
        let mut booking = ClaimBooking {
            task: "task",
            revision: 7,
            node: "node",
            assignment: ClaimBooking::assignment_ref("task", "native-host", 7, "node", 2),
            checkout: BookingCheckout::Canonical,
            proposals: Vec::new(),
            retry_checkpoint: None,
        };
        assert_eq!(
            booking.event_payload(),
            json!({"node":"node","assignment_ref":assignment,"revision":7})
        );
        assert_eq!(booking.checkout_event(), None);

        booking.checkout = BookingCheckout::Review(policy::ReviewSnapshot::Initial);
        assert_eq!(
            booking.checkout_event(),
            Some(("REVIEW_WORKTREE_SELECTED", booking.event_payload()))
        );
        booking.checkout = BookingCheckout::Review(policy::ReviewSnapshot::Retry {
            deferral: 31,
            changed: "snapshot",
        });
        assert_eq!(
            booking.checkout_event(),
            Some((
                "REVIEW_WORKTREE_SELECTED",
                json!({"node":"node","assignment_ref":assignment,"revision":7,
                    "retry_after_deferral":31,"input_changed":"snapshot"})
            ))
        );

        booking.checkout = BookingCheckout::Assignment {
            shared_peer: Some("peer".into()),
            ordinary_isolation: true,
            dirty_batch: None,
        };
        assert_eq!(
            booking.checkout_event(),
            Some((
                "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"node":"node","assignment_ref":assignment,"revision":7,
                    "shared_peer_node":"peer","ordinary_isolation":true,"sprint_dirty_batch":null})
            ))
        );
    }

    #[test]
    fn worker_limit_is_optional_and_preserves_explicit_ceilings() {
        assert_eq!(configured_worker_limit(None), None);
        assert_eq!(configured_worker_limit(Some("invalid")), None);
        assert_eq!(configured_worker_limit(Some("0")), Some(1));
        assert_eq!(configured_worker_limit(Some("1")), Some(1));
        assert_eq!(configured_worker_limit(Some("64")), Some(64));
        assert_eq!(
            configured_worker_limit(Some("18446744073709551615")),
            Some(i64::MAX)
        );
    }

    #[test]
    fn sixty_four_external_steps_allow_internal_review_and_rework_nodes() {
        let mut nodes: Vec<Node> = (0..64)
            .map(|i| Node {
                id: format!("step{i}"),
                stage: "execution".into(),
                status: "completed".into(),
                dependencies: Vec::new(),
            })
            .collect();
        nodes.push(Node {
            id: "_review_1".into(),
            stage: "review".into(),
            status: "completed".into(),
            dependencies: Vec::new(),
        });
        nodes.push(Node {
            id: "_fix_1_step0".into(),
            stage: "execution".into(),
            status: "pending".into(),
            dependencies: vec!["_review_1".into()],
        });
        assert_eq!(
            dependency_ready(&nodes, "execution").unwrap(),
            ["_fix_1_step0"]
        );

        nodes.insert(
            0,
            Node {
                id: "step64".into(),
                stage: "execution".into(),
                status: "pending".into(),
                dependencies: Vec::new(),
            },
        );
        assert!(dependency_ready(&nodes, "execution").is_err());
    }

    #[test]
    fn coordinator_priority_is_optional_and_stable_for_unhinted_nodes() {
        let plan = json!({"tasks":[{"id":"late","priority":20},{"id":"first","priority":1},{"id":"legacy"}]});
        let priorities = coordinator_priorities(&plan);
        assert_eq!(priorities.get("first"), Some(&1));
        assert_eq!(priorities.get("late"), Some(&20));
        assert!(!priorities.contains_key("legacy"));
        assert!(coordinator_priorities(&json!({})).is_empty());
    }
}
