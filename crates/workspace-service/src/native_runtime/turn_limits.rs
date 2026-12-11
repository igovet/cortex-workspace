//! The runtime limits a model turn runs under, shown to the model in one compact
//! `limits` section at delivery and on in-turn continuation prompts.
//!
//! Every value is read from the runtime's own bounds and records: the whole-turn
//! cutoff of the session role (or none), elapsed time, the context the runtime last
//! observed against the session-continuation gate, and the retries and review
//! repairs this node has left. A model cannot plan around a limit it cannot see.
use super::*;
use crate::native_sessions::ObservedContext;

/// Whole-turn budget of an owner-decision turn. The turn reads predecessor reports
/// and pages owner answers before it decides; the earlier bound was the route's
/// 30 s protocol deadline, which ended real turns before any decision.
pub(super) const OWNER_DECISION_TURN_BOUND: Duration = Duration::from_secs(600);
/// Reply budget of a technical-recovery turn, counted from prompt delivery. The
/// packet is inline; the turn may write an owner question with each action's
/// consequences in the task language, which a 60 s bound cut short.
pub(super) const TECHNICAL_RECOVERY_REPLY_BOUND: Duration = Duration::from_secs(300);
/// Whole-turn budget of a peer-coordination turn. The peer messages are inline, but
/// an answer or a checkout-yield decision can need the plan and a report read first.
/// The task driver waits for this turn, so it stays shorter than a decision turn.
pub(super) const PEER_COORDINATION_TURN_BOUND: Duration = Duration::from_secs(300);
/// Whole-turn budget of a shared-conflict turn. Scoping one resolver can need both
/// retained versions and the owning reports read; the task driver waits for it.
pub(super) const SHARED_CONFLICT_TURN_BOUND: Duration = Duration::from_secs(300);

/// The whole-turn cutoff of a session role, counted from prompt delivery, or `None`
/// when the runtime never cuts the turn on time (coordinator, worker and reviewer
/// turns; commands keep their own timeouts).
pub(super) fn whole_turn_budget(
    routes: &dyn NativeRoutes,
    root: &Path,
    role: &SessionRole,
) -> Option<Duration> {
    match role {
        SessionRole::ActiveSteering => Some(routes.active_steering_timeout(root)),
        SessionRole::OwnerDecision { .. } => Some(routes.owner_decision_timeout(root)),
        SessionRole::DependencyHandoff { .. } => Some(routes.dependency_decision_timeout(root)),
        SessionRole::PeerCoordination { .. } => Some(routes.peer_coordination_timeout(root)),
        SessionRole::SharedConflict { .. } => Some(routes.shared_conflict_timeout(root)),
        SessionRole::TechnicalRecovery { .. } => Some(routes.technical_recovery_timeout(root)),
        SessionRole::Coordinator | SessionRole::Handoff { .. } | SessionRole::Worker { .. } => None,
    }
}

/// What the runtime knows of a turn's limits when it delivers a prompt.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct TurnLimits {
    /// Whole-turn cutoff from prompt delivery; `None` when the turn is not cut on time.
    pub budget: Option<Duration>,
    /// Seconds since the turn's prompt was delivered (in-turn continuations only).
    pub turn_elapsed: Option<u64>,
    /// Seconds since the task was created.
    pub task_elapsed: Option<u64>,
    pub context: Option<ObservedContext>,
    /// Ordinary retries this node has left, and the cap.
    pub retries: Option<(u64, u64)>,
    /// Review-requested re-executions this node has left, and the cap.
    pub repairs: Option<(u64, u64)>,
    /// This decision turn is the last one before the runtime replans or asks.
    pub last_decision_turn: bool,
    /// Runtime continuation prompts left in this worker turn (on a continuation).
    pub continuations_left: Option<u64>,
    /// The turn guard's tool-call ceiling for this turn (`native_turn_guard`).
    pub tool_calls: Option<usize>,
}

impl TurnLimits {
    /// The compact `limits` value; only fields the runtime actually knows.
    pub(crate) fn render(&self) -> Value {
        let mut out = serde_json::Map::new();
        out.insert(
            "turn_budget_s".into(),
            self.budget.map_or(Value::Null, |b| json!(b.as_secs())),
        );
        if let Some(elapsed) = self.turn_elapsed {
            out.insert("turn_elapsed_s".into(), json!(elapsed));
        }
        if let Some(elapsed) = self.task_elapsed {
            out.insert("task_elapsed_s".into(), json!(elapsed));
        }
        if let Some(context) = self.context {
            out.insert(
                "context".into(),
                json!({"tokens":context.tokens,"basis":context.basis,
                    "next_node_fresh_above":cortex_core::session_resume::continuation_gate(context.window)}),
            );
        }
        if let Some((left, cap)) = self.retries {
            out.insert("retries_left".into(), json!(format!("{left}/{cap}")));
        }
        if let Some((left, cap)) = self.repairs {
            out.insert("review_repairs_left".into(), json!(format!("{left}/{cap}")));
        }
        if let Some(left) = self.continuations_left {
            out.insert("continuations_left".into(), json!(left));
        }
        if let Some(calls) = self.tool_calls {
            // Hard backstops of every turn: the tool-call ceiling and the silence cut.
            out.insert(
                "backstops".into(),
                json!({"tool_calls":calls,
                    "silent_s":crate::native_turn_guard::SILENCE_LIMIT.as_secs()}),
            );
        }
        if self.last_decision_turn {
            out.insert("last_decision_turn".into(), json!(true));
        }
        out.insert("pace".into(), json!(self.pace()));
        Value::Object(out)
    }

    fn pace(&self) -> String {
        match self.budget {
            Some(budget) => {
                let left = budget.as_secs().saturating_sub(self.turn_elapsed.unwrap_or(0));
                format!("The turn is cut {left} s from now: record your decision or a checkpoint well before then.")
            }
            None => "No whole-turn time cutoff: use the time the work needs; each command keeps its own timeout.".into(),
        }
    }
}

/// Insert `limits` into a JSON-object prompt, or append it as one line.
pub(crate) fn attach(prompt: &str, limits: &TurnLimits) -> String {
    let value = limits.render();
    if let Ok(mut object) = serde_json::from_str::<serde_json::Map<String, Value>>(prompt) {
        object.insert("limits".into(), value);
        return Value::Object(object).to_string();
    }
    format!("{prompt}\n\nlimits: {value}")
}

/// The recorded facts of a turn's limits: task age, and for a worker node its
/// remaining ordinary retries and review repairs in the current plan revision.
pub(super) fn recorded(
    db: &rusqlite::Connection,
    task: &str,
    assignment: Option<&str>,
) -> CoreResult<TurnLimits> {
    use rusqlite::OptionalExtension;
    let mut limits = TurnLimits::default();
    // The store keeps RFC 3339 timestamps; SQLite reads them with their offset.
    let elapsed: Option<Option<i64>> = db
        .query_row(
            "SELECT CAST(strftime('%s','now') AS INTEGER)-CAST(strftime('%s',created_at) AS INTEGER)
             FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )
        .optional()?;
    limits.task_elapsed = elapsed.flatten().and_then(|s| u64::try_from(s).ok());
    let Some(assignment) = assignment else {
        return Ok(limits);
    };
    let node: Option<(String, i64, String)> = db
        .query_row(
            "SELECT node_id,revision,stage FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((node, revision, stage)) = node else {
        return Ok(limits);
    };
    use cortex_core::scheduler::retry::{ordinary_retries_used, ORDINARY_RETRY_CAP};
    let cap = ORDINARY_RETRY_CAP as u64;
    let used = ordinary_retries_used(db, task, &node, revision)? as u64;
    limits.retries = Some((cap.saturating_sub(used), cap));
    if stage == "execution" {
        use cortex_core::lifecycle::node_review::{reexecutions_used, MAX_REEXECUTIONS};
        let cap = MAX_REEXECUTIONS.max(0) as u64;
        let used = reexecutions_used(db, task, revision, &node)?.max(0) as u64;
        limits.repairs = Some((cap.saturating_sub(used), cap));
    }
    Ok(limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Plain;
    impl NativeRoutes for Plain {
        fn route(&self, _: &Path, _: &str) -> CoreResult<crate::native_sessions::SessionRoute> {
            Err(CoreError::Refused("unused"))
        }
    }

    /// The route's protocol deadline in production (`native_routes::session`).
    const PROTOCOL_DEADLINE: Duration = Duration::from_secs(30);

    #[test]
    fn scoped_turns_get_a_budget_longer_than_the_protocol_deadline() {
        let root = Path::new("/");
        let budget = |role: SessionRole| whole_turn_budget(&Plain, root, &role);
        let scoped = [
            (
                SessionRole::OwnerDecision {
                    obstacle: "o".into(),
                },
                Duration::from_secs(600),
            ),
            (
                SessionRole::DependencyHandoff {
                    wait: "w".into(),
                    snapshot: "s".into(),
                    repair: false,
                },
                Duration::from_secs(600),
            ),
            (
                SessionRole::PeerCoordination { through: 1 },
                Duration::from_secs(300),
            ),
            (
                SessionRole::SharedConflict {
                    conflict: "c".into(),
                },
                Duration::from_secs(300),
            ),
            (
                SessionRole::TechnicalRecovery {
                    request: "r".into(),
                    action: "a".into(),
                },
                Duration::from_secs(300),
            ),
            (SessionRole::ActiveSteering, Duration::from_secs(600)),
        ];
        for (role, expected) in scoped {
            let got = budget(role).expect("scoped turns keep a backstop");
            assert_eq!(got, expected);
            assert!(got >= 10 * PROTOCOL_DEADLINE, "{got:?}");
        }
        for role in [
            SessionRole::Coordinator,
            SessionRole::Handoff { node: "n".into() },
            SessionRole::Worker {
                assignment: "a".into(),
            },
        ] {
            assert_eq!(budget(role), None);
        }
    }

    #[test]
    fn a_worker_section_shows_context_gate_retries_and_repairs() {
        let limits = TurnLimits {
            task_elapsed: Some(125),
            context: Some(ObservedContext {
                tokens: 64_000,
                window: None,
                basis: "reported",
            }),
            retries: Some((1, 2)),
            repairs: Some((2, 2)),
            tool_calls: Some(2_000),
            ..TurnLimits::default()
        };
        let value = limits.render();
        assert_eq!(value["backstops"]["tool_calls"], 2_000);
        assert_eq!(value["backstops"]["silent_s"], 1_200);
        assert_eq!(value["turn_budget_s"], Value::Null);
        assert_eq!(value["task_elapsed_s"], 125);
        assert_eq!(value["context"]["tokens"], 64_000);
        assert_eq!(value["context"]["next_node_fresh_above"], 120_000);
        assert_eq!(value["retries_left"], "1/2");
        assert_eq!(value["review_repairs_left"], "2/2");
        assert!(value["pace"]
            .as_str()
            .unwrap()
            .starts_with("No whole-turn time cutoff"));
        // Small by construction: the startup context is already large.
        assert!(value.to_string().len() < 400, "{}", value);
    }

    #[test]
    fn the_context_gate_follows_a_reported_window() {
        let limits = TurnLimits {
            context: Some(ObservedContext {
                tokens: 90_000,
                window: Some(128_000),
                basis: "reported",
            }),
            ..TurnLimits::default()
        };
        // 128 000 - 12 000 brief allowance - a fifth of the window kept free.
        assert_eq!(limits.render()["context"]["next_node_fresh_above"], 90_400);
    }

    #[test]
    fn a_bounded_turn_shows_its_cutoff_and_the_time_left() {
        let limits = TurnLimits {
            budget: Some(Duration::from_secs(600)),
            turn_elapsed: Some(240),
            last_decision_turn: true,
            ..TurnLimits::default()
        };
        let value = limits.render();
        assert_eq!(value["turn_budget_s"], 600);
        assert_eq!(value["turn_elapsed_s"], 240);
        assert_eq!(value["last_decision_turn"], true);
        assert!(
            value["pace"]
                .as_str()
                .unwrap()
                .contains("cut 360 s from now"),
            "{value}"
        );
    }

    #[test]
    fn limits_join_a_json_brief_or_follow_a_text_prompt() {
        let limits = TurnLimits {
            budget: Some(Duration::from_secs(300)),
            ..TurnLimits::default()
        };
        let brief: Value =
            serde_json::from_str(&attach(r#"{"stage":"execution"}"#, &limits)).unwrap();
        assert_eq!(brief["stage"], "execution");
        assert_eq!(brief["limits"]["turn_budget_s"], 300);
        let text = attach("Handle the pending peer messages.", &limits);
        let (head, tail) = text.split_once("\n\nlimits: ").unwrap();
        assert_eq!(head, "Handle the pending peer messages.");
        assert_eq!(
            serde_json::from_str::<Value>(tail).unwrap()["turn_budget_s"],
            300
        );
    }

    #[test]
    fn recorded_limits_count_this_nodes_retries_and_repairs() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_tasks(task_id TEXT,revision INTEGER,state TEXT,created_at TEXT);
             CREATE TABLE runtime_nodes(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,stage TEXT);
             CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id TEXT,type TEXT,actor TEXT,payload_json TEXT);",
        )
        .unwrap();
        // The store's own timestamp shape (`cortex_core::now`), 90 s ago.
        db.execute(
            "INSERT INTO runtime_tasks VALUES('t',3,'EXECUTING',
             strftime('%Y-%m-%dT%H:%M:%f000+00:00','now','-90 seconds'))",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO runtime_nodes VALUES('t',3,'build','a2','execution')",
            [],
        )
        .unwrap();
        for (kind, payload) in [
            ("ASSIGNMENT_RETRIED", r#"{"node":"build","revision":3}"#),
            (
                "ASSIGNMENT_RETRIED",
                r#"{"node":"build","revision":3,"route_failure":true}"#,
            ),
            ("ASSIGNMENT_RETRIED", r#"{"node":"build","revision":2}"#),
            (
                "NODE_REVIEW_SETTLED",
                r#"{"node":"build","revision":3,"disposition":"reexecute"}"#,
            ),
        ] {
            db.execute(
                "INSERT INTO runtime_events(task_id,type,actor,payload_json) VALUES('t',?,'runtime',?)",
                (kind, payload),
            )
            .unwrap();
        }
        let limits = recorded(&db, "t", Some("a2")).unwrap();
        assert_eq!(limits.retries, Some((1, 2)));
        assert_eq!(limits.repairs, Some((1, 2)));
        assert!(limits.task_elapsed.is_some_and(|s| (89..=120).contains(&s)));
        let coordinator = recorded(&db, "t", None).unwrap();
        assert_eq!((coordinator.retries, coordinator.repairs), (None, None));
    }
}
