use cortex_core::{OpenMode, ProjectKey, Store, StoreChannel};
#[path = "../../../../tests/fixtures/plan-choice-defaults.rs"]
pub mod fixture_choices;

use std::{os::unix::fs::DirBuilderExt, path::PathBuf};
pub struct Project(pub PathBuf);
impl Project {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cortex-core-test-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
    pub fn key(&self) -> ProjectKey {
        ProjectKey::new(&self.0, StoreChannel::Dev).unwrap()
    }
    #[allow(dead_code)]
    pub fn open(&self) -> Store {
        Store::open(self.key(), OpenMode::Initialize).unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[allow(dead_code)]
pub fn count(store: &Store, table: &str) -> i64 {
    store
        .read(|db| Ok(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?))
        .unwrap()
}

/// Submit a synthetic provider's explicit decision through the real scoped
/// channel in policy tests that check the owner response after consultation.
#[allow(dead_code)]
pub fn coordinator_repairs_recovery(
    db: &rusqlite::Transaction<'_>,
    task: &str,
) -> cortex_core::CoreResult<cortex_core::TaskState> {
    coordinator_retries_with_guidance(db, task, "Use the retained reports to split the remaining implementation into independently verifiable nodes; preserve completed results and every original outcome.")
}

#[allow(dead_code)]
pub fn coordinator_retries_with_guidance(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    reason: &str,
) -> cortex_core::CoreResult<cortex_core::TaskState> {
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::automatic::{self, ConsultationAdmission, ConsultationDecision},
        ownership::OwnerEpoch,
    };
    let owner = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )?;
    let owed = automatic::owed(db, task)?.expect("pending technical stop");
    let ConsultationAdmission::Run(admission) =
        automatic::admit_consultation_tx(db, task, owed.event)?
    else {
        panic!("technical stop was not eligible for consultation");
    };
    let request = format!("stop:{}:{admission}", owed.event);
    let channel = channels::issue_tx(
        db,
        task,
        &owner,
        Principal::TechnicalRecovery {
            request: &request,
            action: "retry",
        },
    )?;
    channels::bind_session_tx(db, &channel, "fixture-coordinator")?;
    let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
    if automatic::consultation_is_coordinator_recovery(&owed.evidence) {
        let refused = channels::record_technical_recovery_tx(
            db,
            &identity,
            &channel.channel_id,
            &serde_json::json!({"decision":"ask_owner","reason":"Ask to continue","question":{}}),
        )
        .unwrap_err();
        assert_eq!(
            refused.code(),
            cortex_core::lifecycle::owner_gate::PROCESS_MATTER
        );
    }
    channels::record_technical_recovery_tx(
        db,
        &identity,
        &channel.channel_id,
        &serde_json::json!({"decision":"retry","reason":reason}),
    )?;
    channels::revoke_tx(db, &channel.channel_id)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&channel.channel_id],
    )?;
    automatic::finish_consultation_tx(db, task, owed.event, ConsultationDecision::Retry)?;
    Ok(cortex_core::lifecycle::domain::task_tx(db, task)?.0)
}

#[allow(dead_code)]
pub fn coordinator_asks_for_recovery(
    db: &rusqlite::Transaction<'_>,
    task: &str,
) -> cortex_core::CoreResult<cortex_core::TaskState> {
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::automatic::{self, ConsultationAdmission, ConsultationDecision},
        ownership::OwnerEpoch,
    };
    let owner = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )?;
    let owed = automatic::owed(db, task)?.expect("pending technical stop");
    let ConsultationAdmission::Run(admission) =
        automatic::admit_consultation_tx(db, task, owed.event)?
    else {
        panic!("technical stop was not eligible for consultation");
    };
    let request = format!("stop:{}:{admission}", owed.event);
    let channel = channels::issue_tx(
        db,
        task,
        &owner,
        Principal::TechnicalRecovery {
            request: &request,
            action: "retry",
        },
    )?;
    channels::bind_session_tx(db, &channel, "fixture-coordinator")?;
    let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
    let actions = automatic::consultation_question_actions(db, task, &request)?;
    // Fixed option labels are English whatever the task language.
    let ru = false;
    let path = actions.contains(&"git_setup");
    let no_progress = actions.contains(&"pause");
    let retry_only =
        actions.len() == 3 && owed.evidence["reason"] != "goal_not_met" && !no_progress;
    let labels = |action| match (action, ru) {
        ("retry_now", false) if path => "Retry now: re-check the current project folder once",
        ("retry_now", false) if retry_only => "Retry now: continue on the current approach",
        ("retry_now", false) => "Retry now: start a new round of every strategy",
        ("git_setup", false) => {
            "Set up Git: initialize Git here, ignore generated folders, then re-check once"
        }
        ("other_approach", false) => {
            "Another approach: describe in your answer what to do differently"
        }
        ("accept_unverified", false) => {
            "Accept unverified: record this as not verified and finish the task"
        }
        ("pause", false) => "Pause until something outside changes",
        ("retry_once", false) => "Try once more",
        ("close_as_is", false) => "Close as is",
        ("retry_later", false) => "Retry later: try again automatically in 30 minutes",
        _ => panic!("missing fixture label for {action}"),
    };
    let options = actions
        .into_iter()
        .map(|action| serde_json::json!({"action":action,"label":labels(action)}))
        .collect::<Vec<_>>();
    let summary = owed.evidence["technical_stop"]["text"].as_str().unwrap();
    let headline = summary.lines().next().unwrap();
    let text = if !summary.contains('\n') && summary.chars().count() <= 240 {
        summary
    } else {
        headline
    };
    let text: String = text.chars().take(240).collect();
    let description = (text != summary).then(|| summary.chars().take(3500).collect::<String>());
    let recommended = if no_progress {
        "pause"
    } else if retry_only {
        "retry_now"
    } else {
        "retry_later"
    };
    channels::record_technical_recovery_tx(
        db,
        &identity,
        &channel.channel_id,
        &serde_json::json!({"decision":"ask_owner","reason":"The retained technical evidence requires an owner decision.",
            "question":{"text":text,"description":description,"options":options,"recommended":recommended}}),
    )?;
    channels::revoke_tx(db, &channel.channel_id)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&channel.channel_id],
    )?;
    automatic::finish_consultation_tx(db, task, owed.event, ConsultationDecision::AskOwner)?;
    Ok(cortex_core::lifecycle::domain::task_tx(db, task)?.0)
}

/// A plan fixture with the goal outcomes every plan names: one outcome `goal`,
/// delivered by every task.
#[allow(dead_code)]
pub fn with_goal(plan: &serde_json::Value) -> serde_json::Value {
    let mut plan = plan.clone();
    fixture_choices::fill_plan_choices(&mut plan);
    if plan["outcomes"].is_null() {
        plan["outcomes"] =
            serde_json::json!([{"id":"goal","statement":"The requested work is done"}]);
        for task in plan["tasks"].as_array_mut().into_iter().flatten() {
            if task["delivers"].is_null() {
                task["delivers"] = serde_json::json!(["goal"]);
            }
        }
    }
    plan
}

/// A scripted coordinator selects a strategy through the real admitted tool.
#[allow(dead_code)]
pub fn coordinator_selects_strategy(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    strategy: &str,
    reason: &str,
) -> cortex_core::CoreResult<()> {
    use cortex_core::lifecycle::automatic::{self, ConsultationAdmission};
    let owed = automatic::owed(db, task)?.expect("strategy decision");
    let ConsultationAdmission::Run(admission) =
        automatic::admit_consultation_tx(db, task, owed.event)?
    else {
        panic!("no decision admission")
    };
    select_admitted_strategy(db, task, owed.event, admission, strategy, reason)
}

/// Older versions admitted another consultation after an uncertain command.
/// Reconstruct only that obsolete admission. The channel, decision and receipt
/// still go through their normal transaction paths.
#[allow(dead_code)]
pub fn legacy_coordinator_selects_strategy(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    strategy: &str,
    reason: &str,
) -> cortex_core::CoreResult<()> {
    use cortex_core::lifecycle::{automatic, event_tx};
    let owed = automatic::owed(db, task)?.expect("prior strategy decision");
    let status = &owed.evidence["technical_consultation"];
    if status["attempts"] == 0 {
        return coordinator_selects_strategy(db, task, strategy, reason);
    }
    assert!(status["active"].is_null());
    assert_eq!(status["last_reason"], "consultation_effects_uncertain");
    let admission = event_tx(
        db,
        task,
        "AUTOMATIC_TECHNICAL_CONSULTATION_STARTED",
        serde_json::json!({"continuation_event":owed.event}),
    )?;
    select_admitted_strategy(db, task, owed.event, admission, strategy, reason)
}

fn select_admitted_strategy(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    event: i64,
    admission: i64,
    strategy: &str,
    reason: &str,
) -> cortex_core::CoreResult<()> {
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::automatic::{self, ConsultationDecision},
    };
    let request = format!("stop:{event}:{admission}");
    let owner = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(cortex_core::ownership::OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )?;
    let c = channels::issue_tx(
        db,
        task,
        &owner,
        Principal::TechnicalRecovery {
            request: &request,
            action: "retry",
        },
    )?;
    channels::bind_session_tx(db, &c, "fixture-strategy-decision")?;
    let identity = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
    channels::record_technical_recovery_tx(
        db,
        &identity,
        &c.channel_id,
        &serde_json::json!({"decision":"retry","strategy":strategy,"reason":reason}),
    )?;
    channels::revoke_tx(db, &c.channel_id)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&c.channel_id],
    )?;
    automatic::finish_consultation_tx(db, task, event, ConsultationDecision::Retry)
}

/// Exercise the owner-routing authoring limit and the ordinary free-text answer.
#[allow(dead_code)]
pub fn answer_delivery_input(
    db: &rusqlite::Transaction<'_>,
    task: &str,
) -> cortex_core::CoreResult<()> {
    use cortex_core::lifecycle::{automatic, domain, question_routing as routing, waits};
    let owner = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(cortex_core::ownership::OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )?;
    assert!(routing::pending(db, task)?);
    for _ in 0..automatic::CONSULTATION_ATTEMPT_LIMIT {
        db.execute("UPDATE runtime_events SET created_at='2001-01-01T00:00:00Z' WHERE task_id=? AND type='OWNER_ROUTING_QUESTION_SETTLED'", [task])?;
        let request = routing::begin(db, task, &owner)?.unwrap();
        assert_eq!(request.packet["kind"], "technical_delivery_scope");
        routing::settle(db, task, &owner, &request.key, "provider_unavailable")?;
    }
    assert!(!routing::pending(db, task)?);
    assert!(routing::begin(db, task, &owner)?.is_none());
    let id: String = db.query_row(
        "SELECT id FROM pending_questions WHERE task_id=? AND status='open' AND options_json='[]'",
        [task],
        |r| r.get(0),
    )?;
    assert!(waits::answer_tx(
        db,
        task,
        &id,
        "Use the supplied acceptance criteria for the local deliverable.",
        "text",
        None
    )?);
    assert_eq!(
        domain::task_tx(db, task)?.0,
        cortex_core::TaskState::Planning
    );
    assert!(!waits::answer_tx(db, task, &id, "Duplicate", "text", None)?);
    Ok(())
}

/// Drive the same authenticated decision and resume as the native coordinator.
#[allow(dead_code)]
pub fn authorize_review_repair(
    db: &rusqlite::Transaction<'_>,
    task: &str,
) -> cortex_core::CoreResult<serde_json::Value> {
    use cortex_core::lifecycle::automatic;
    let pending = automatic::owed(db, task)?.expect("review decision");
    assert_eq!(
        pending.evidence["reason"],
        "review_findings_require_coordinator"
    );
    let packet = &pending.evidence["review_recovery"];
    assert!(
        packet["report_ref"].is_string(),
        "missing scoped review packet {packet}"
    );
    assert!(automatic::resume_tx(db, task, pending.event)?.is_none());
    coordinator_selects_strategy(
        db,
        task,
        "targeted_repair",
        &format!(
            "Assign the listed owners to verify this correction against the affected behavior. {}",
            packet["findings"][0]["fix"].as_str().unwrap_or_default()
        ),
    )?;
    let selected = automatic::owed(db, task)?.expect("selected repair");
    assert_eq!(selected.evidence["strategy"], "targeted_repair");
    let resumed = automatic::resume_tx(db, task, selected.event)?.expect("repair resumed");
    assert_eq!(resumed["resume"], "execution");
    assert!(automatic::resume_tx(db, task, selected.event)?.is_none());
    Ok(packet.clone())
}

/// Turn a store just created by `Store::open` (format 14, file-backed history
/// views) into a genuine format-12 store: SQL history tables, no `history.index`
/// and no `history_roots`. Only for fixtures that need a pre-format-14 database;
/// history rows are not carried over, so call it before any history is written.
#[allow(dead_code)]
pub fn make_format12(database: &std::path::Path) {
    let db = rusqlite::Connection::open(database).unwrap();
    db.execute_batch(
        "DROP TRIGGER IF EXISTS history_session_DELETE;
         DROP TRIGGER IF EXISTS history_session_UPDATE;
         DROP VIEW IF EXISTS host_transcript;
         DROP VIEW IF EXISTS host_updates;
         DROP TABLE IF EXISTS history_roots;
         PRAGMA user_version=12;",
    )
    .unwrap();
    // The current installer recreates the SQL history tables and their indexes
    // because `history_roots` is gone.
    let tx = db.unchecked_transaction().unwrap();
    cortex_core::store::schema::install(&tx).unwrap();
    tx.commit().unwrap();
    let _ = std::fs::remove_file(database.parent().unwrap().join("history.index"));
}
