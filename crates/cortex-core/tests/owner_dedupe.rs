//! The owner is never asked the same thing twice, and the same review findings,
//! access request or rate limit never cycle. Event shapes are minimal copies of
//! real owner-store records (2026-11-21): Youtube t_f2c20 37345-37554 (declined
//! generated-file reads re-asked after every plan), t_e8b28e435551 16107-16213 (the
//! same question asked twice), Business t_d530de978253 (nine review-cycle ladders)
//! and AI-Frontier t_a1a28b962190 324515-324518 (a registry 429 routed as access).
mod support;
use cortex_core::{
    lifecycle::{self, domain, obstacles, review, skill_proposals, waits, TaskMachine},
    workspace::{self, NativeExecutionPolicy},
    Store, TaskState,
};
use serde_json::{json, Value};
use support::Project;

fn started() -> (Project, Store, String) {
    let p = Project::new();
    let s = p.open();
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [p.0.to_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let draft = workspace::create_draft(
        &s,
        "p",
        "owner",
        &json!({
        "protocol":{"major":1,"minor":8},"requestId":"draft","projectId":"p","actorId":"owner",
        "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Implement the change","checkout":{"kind":"main"}}}),
    )
    .unwrap()
    .receipt;
    let start = json!({"protocol":{"major":1,"minor":8},"requestId":"start","projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft["target"],"expectedVersion":draft["entityVersion"],"ownerEpoch":null,"payload":{}});
    let receipt = workspace::start_native_input_with_policy(
        &s,
        "p",
        "owner",
        &start,
        None,
        None,
        Some(NativeExecutionPolicy::AutomaticContinuation),
    )
    .unwrap();
    let task = receipt["task"].as_str().unwrap().to_owned();
    (p, s, task)
}

fn count(s: &Store, task: &str, kind: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
            (task, kind),
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

fn latest(s: &Store, task: &str, kind: &str) -> Value {
    s.read(|db| {
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id DESC LIMIT 1",
            (task, kind),
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    })
    .unwrap()
}

/// The newest `LOOP_OBSERVED` of one loop kind (the ladder records its own as well).
fn observed(s: &Store, task: &str, kind: &str) -> Value {
    s.read(|db| {
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='LOOP_OBSERVED'
             AND json_extract(payload_json,'$.kind')=? ORDER BY id DESC LIMIT 1",
            (task, kind),
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    })
    .unwrap()
}

fn node_result(s: &Store, task: &str, assignment: &str) -> Value {
    s.read(|db| {
        let raw: String = db.query_row(
            "SELECT result_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
            (task, assignment),
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    })
    .unwrap()
}

/// The owner's recorded answer to a coordinator question, as the answer route stores it.
fn answered(db: &rusqlite::Transaction<'_>, task: &str, id: &str, text: &str, answer: &str) {
    db.execute(
        "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,answer_text,answer_source,created_at,answered_at)
         VALUES (?,?,?,?,'[\"Close as is\",\"Read every file\"]','answered',?,'text','now','now')",
        (id, task, format!("k-{id}"), text, answer),
    )
    .unwrap();
    lifecycle::event_tx(
        db,
        task,
        "NATIVE_QUESTION_ANSWERED",
        json!({"question_id":id,"answer_source":"text"}),
    )
    .unwrap();
    lifecycle::event_tx(
        db,
        task,
        "USER_ANSWER_RECEIVED",
        json!({"question_id":id,"answer_source":"text"}),
    )
    .unwrap();
}

const TWINS: &str = "channels/life-is-broken/graphics/characters/shopper-card-rack-wide.json, shopper-freezer-wide.json, shopper-queue-wide.json";

/// Youtube t_f2c20 37345 -> 37453: the decided item "three twins" came back split into
/// one item per file and with a reworded reason; it is a disclosed limit, not a question.
#[test]
fn a_reworded_answered_review_item_is_disclosed_not_asked() {
    let (_p, s, task) = started();
    s.write(|db| {
        lifecycle::event_tx(db, &task, "REVIEW_DEAD_END_ROUTED", json!({"review":"_review_1","revision":43,"verdict":"INCOMPLETE",
            "blocked":[{"blocker":"owner_decision","item":TWINS,
                "reason":"The owner declined a full read of generated files; work accepted in substance."}]}))?;
        answered(db, &task, "pq_33e0f872a56440018a65c3a98935d5e0", "How to close t08?",
            "Leave t08 formally incomplete and close it as accepted in substance");
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=44,plan_json='{\"tasks\":[]}' WHERE task_id=?", [&task])?;
        let result = json!({"verdict":"INCOMPLETE","report_ref":"r_6b194c772fbc","checks":[],"project_digest":"a".repeat(64),
            "not_covered":[
                {"item":"channels/life-is-broken/graphics/characters/shopper-card-rack-wide.json","blocker":"owner_decision",
                 "reason":"Declined by the owner. Substitute evidence: tests assert twin equivalence."},
                {"item":"channels/life-is-broken/graphics/characters/shopper-freezer-wide.json","blocker":"owner_decision",
                 "reason":"Same owner decision as above."},
                {"item":"assets/preview.png","blocker":"tool_unavailable","reason":"image"}]});
        db.execute("INSERT INTO runtime_nodes VALUES (?,44,'_review_1','worker-code-reviewer','Review','[]','[\"**\"]','review','completed','rv44',?)",
            (&task, result.to_string()))?;
        review::advance_tx(db, &task)?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Recovering);
        let pending = lifecycle::automatic::owed(db, &task)?.unwrap();
        let gaps = pending.evidence["review_evidence_gap"]["gaps"].as_array().unwrap();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0]["item"], "assets/preview.png");
        support::coordinator_selects_strategy(db, &task, "reassign", "Use an authorized image inspection route for the missing preview evidence.")?;
        let selected = lifecycle::automatic::owed(db, &task)?.unwrap();
        lifecycle::automatic::resume_tx(db, &task, selected.event)?.unwrap();
        // A later review after the coordinator changed the approach.
        db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id=?", [&task])?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,44,'_review_2','worker-code-reviewer','Review','[]','[\"**\"]','review','pending',NULL,NULL)", [&task])?;
        // The follow-up read the image; only the owner's decided items stay open.
        let mut follow = result.clone();
        follow["report_ref"] = json!("r_follow");
        follow["not_covered"].as_array_mut().unwrap().pop();
        db.execute(
            "UPDATE runtime_nodes SET status='completed',assignment_ref='rv44b',result_json=? WHERE task_id=? AND revision=44 AND status='pending'",
            (follow.to_string(), &task),
        )?;
        review::advance_tx(db, &task)?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Verifying);
        Ok(())
    })
    .unwrap();
    assert_eq!(count(&s, &task, "REVIEW_RERUN"), 0);
    assert_eq!(count(&s, &task, "REVIEW_LIMIT_DISCLOSED"), 1);
    assert_eq!(count(&s, &task, "OWNER_DECISION_REQUIRED"), 0);
    assert_eq!(
        count(&s, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
        1
    );
    let broken = latest(&s, &task, "LOOP_BROKEN");
    assert_eq!(
        (broken["kind"].as_str(), broken["action"].as_str()),
        (Some("owner_decision"), Some("disclosed_limit"))
    );
    assert!(broken["answer"]
        .as_str()
        .unwrap()
        .contains("accepted in substance"));
    let result = node_result(&s, &task, "rv44b");
    let names: Vec<&str> = result["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("Review did not read channels/")),
        "{names:?}"
    );
    assert!(result["checks"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["outcome"] == "unverified"));

    // A reason that cites an answered owner question is decided by that answer alone.
    let (_p, s, task) = started();
    s.write(|db| {
        answered(
            db,
            &task,
            "pq_643872de625f473c8e4c9c9a8c19aaf4",
            "Read the generated files?",
            "No, close as is",
        );
        assert_eq!(
            review::decided_owner_item_tx(
                db,
                &task,
                "channels/life-is-broken/tools/character-prep/shopper-art.mjs",
                "Owner answers pq_643872de625f473c8e4c9c9a8c19aaf4 declined a full read"
            )?
            .as_deref(),
            Some("No, close as is")
        );
        // An unrelated item without an answer is still the owner's to decide.
        assert_eq!(
            review::decided_owner_item_tx(db, &task, "docs/pricing.md", "pricing policy")?,
            None
        );
        Ok(())
    })
    .unwrap();
}

/// Youtube t_f2c20 37453 -> 37538: the same decision in a new revision, through the
/// stop route, is applied, never another OWNER_DECISION_REQUIRED and `ask_owner`.
#[test]
fn coordinator_can_apply_an_answer_from_an_earlier_revision_without_reasking() {
    let (_p, s, task) = started();
    let fail = |revision: i64, node: &str, detail: &str| {
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=?,plan_json='{\"tasks\":[],\"verification\":[]}' WHERE task_id=?",
                (revision, &task))?;
            let failed = json!({"assignment_outcome":"failed","report_ref":"r_aaaaaaaaaaaa","checks":[],"summary":"stuck",
                "blocker":{"kind":"owner_decision","detail":detail}});
            db.execute("INSERT INTO runtime_nodes VALUES (?,?,?,'worker-backend-dev','A','[]','[\"src\"]','execution','failed',?,?)",
                (&task, revision, node, format!("asg-{node}"), failed.to_string()))?;
            obstacles::classify_failed_tx(db, &task)?;
            Ok(())
        })
        .unwrap()
    };
    fail(1, "export", "Keep the deprecated /v1/export endpoint for existing clients or remove it in this release?");
    assert_eq!(count(&s, &task, "OWNER_DECISION_REQUIRED"), 1);
    assert_eq!(count(&s, &task, "USER_QUESTION_REQUESTED"), 0);
    s.write(|db| {
        answered(db, &task, "coordinator-question", "Keep the deprecated /v1/export endpoint for existing clients or remove it in this release?", "Remove it in this release");
        Ok(())
    }).unwrap();
    fail(2, "export_cleanup", "Whether to keep the deprecated /v1/export endpoint for existing clients or remove it is the owner's choice.");
    s.write(|db| {
        let trigger = obstacles::decision_trigger(db, &task, None)?.unwrap();
        assert_eq!(trigger.node, "export_cleanup");
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [&task],
            |r| Ok(cortex_core::ownership::OwnerEpoch { owner:r.get(0)?, epoch:r.get(1)? }))?;
        let credential = cortex_core::channels::issue_tx(db, &task, &owner,
            cortex_core::channels::Principal::OwnerDecision { obstacle: &trigger.obstacle })?;
        cortex_core::channels::bind_session_tx(db, &credential, "fixture")?;
        cortex_core::recovery_context::generation_tx(db, &credential, "session_open", None)?;
        let (delivery,_) = cortex_core::recovery_context::delivery_tx(db,&credential)?;
        let entries = cortex_core::recovery_context::decision_inline(db,&task)?;
        cortex_core::recovery_context::record_decision_inline_tx(db,&task,&credential.channel_id,&delivery,&entries)?;
        db.execute("UPDATE capsule_deliveries SET state='transmitted' WHERE id=?", [&delivery])?;
        assert!(obstacles::coordinator_retry_decision_tx(db, &task, &credential.channel_id, "wrong",
            &json!({"obstacle":"od_stale","owner_question_id":"coordinator-question","refined_brief":"Remove it"})).is_err());
        assert!(obstacles::coordinator_retry_decision_tx(db, &task, &credential.channel_id, "no-answer",
            &json!({"obstacle":trigger.obstacle,"owner_question_id":"missing","refined_brief":"Remove it"})).is_err());
        let args = json!({"obstacle":trigger.obstacle,"owner_question_id":"coordinator-question","refined_brief":"Remove /v1/export from the local change."});
        let result = obstacles::coordinator_retry_decision_tx(db, &task, &credential.channel_id, "retry", &args)?;
        assert_eq!(result["node"], "export_cleanup");
        assert_eq!(obstacles::coordinator_retry_decision_tx(db, &task, &credential.channel_id, "retry", &args)?, result);
        assert!(obstacles::coordinator_retry_decision_tx(db, &task, &credential.channel_id, "another", &args).is_err());
        assert!(!obstacles::fallback_decision_tx(db, &task, &trigger.obstacle, "timeout")?);
        assert_eq!(obstacles::retry_decision_brief(db, &task, "export_cleanup", 2)?.as_deref(),
            Some("Remove /v1/export from the local change."));
        let old: String = db.query_row("SELECT status FROM runtime_nodes WHERE task_id=? AND revision=1", [&task], |r| r.get(0))?;
        assert_eq!(old, "failed");
        Ok(())
    }).unwrap();
    assert_eq!(
        latest(&s, &task, "ASSIGNMENT_RETRIED")["decided_by"],
        "coordinator"
    );
    assert_eq!(count(&s, &task, "ASSIGNMENT_RETRIED"), 1);
    assert_eq!(count(&s, &task, "USER_QUESTION_REQUESTED"), 0);
    s.read(|db| {
        let questions: i64 = db.query_row("SELECT count(*) FROM pending_questions WHERE task_id=? AND dedup_key LIKE 'obstacle:%'",
            [&task], |r| r.get(0))?;
        assert_eq!(questions, 0);
        Ok(())
    }).unwrap();
}

/// The capsule previews owner answers (300/400 characters). A clipped preview is
/// marked incomplete and never authorizes a retry by itself: the decision turn gets
/// the whole question and answer, and an answer too long to deliver is refused.
#[test]
fn a_clipped_owner_answer_authorizes_a_retry_only_when_delivered_in_full() {
    use cortex_core::recovery_context;
    let (_p, s, task) = started();
    let question = format!(
        "{}Keep the deprecated /v1/export endpoint for existing clients?",
        "The export clients migrate on their own schedule and some still call it. ".repeat(5)
    );
    assert!(question.chars().count() > 300);
    let decisive = "but keep the old endpoint until the migration finishes";
    let answer = format!(
        "{}Remove it in this release, {decisive}.",
        "The local change may remove the export handler and its tests. ".repeat(7)
    );
    assert!(answer[..answer.find(decisive).unwrap()].chars().count() > 400);
    let huge = format!(
        "{}only after the owner signs off.",
        "Remove it. ".repeat(400)
    );
    assert!(huge.chars().count() > recovery_context::OWNER_ANSWER_EVIDENCE_CHARS);
    s.write(|db| {
        answered(db, &task, "pq_huge", "Remove /v1/export?", &huge);
        answered(db, &task, "pq_long", &question, &answer);
        answered(db, &task, "pq_short", "Which branch?", "dev");
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json='{\"tasks\":[],\"verification\":[]}' WHERE task_id=?", [&task])?;
        let failed = json!({"assignment_outcome":"failed","report_ref":"r_aaaaaaaaaaaa","checks":[],"summary":"stuck",
            "blocker":{"kind":"owner_decision","detail":"Keep /v1/export for existing clients or remove it?"}});
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'export','worker-backend-dev','A','[]','[\"src\"]','execution','failed','asg-export',?)",
            (&task, failed.to_string()))?;
        obstacles::classify_failed_tx(db, &task)?;
        // The capsule preview is visibly clipped and drops the decisive condition.
        let ctx = recovery_context::snapshot(db, &task)?;
        let listed = ctx["owner_decisions_so_far"]["answers"].as_array().unwrap().clone();
        let entry = |id: &str| listed.iter().find(|a| a["question_id"] == id).unwrap().clone();
        let preview = entry("pq_long");
        assert_eq!(preview["complete"], false);
        assert!(preview["question"].as_str().unwrap().ends_with('…'));
        assert!(preview["answer"].as_str().unwrap().ends_with('…'));
        assert!(!preview["answer"].as_str().unwrap().contains(decisive));
        assert_eq!(preview["answer_chars"], answer.chars().count());
        assert_eq!(preview["question_chars"], question.chars().count());
        assert_eq!(entry("pq_short")["complete"], true);
        assert_eq!(entry("pq_short")["answer"], "dev");
        let trigger = obstacles::decision_trigger(db, &task, None)?.unwrap();
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [&task],
            |r| Ok(cortex_core::ownership::OwnerEpoch { owner:r.get(0)?, epoch:r.get(1)? }))?;
        let credential = cortex_core::channels::issue_tx(db, &task, &owner,
            cortex_core::channels::Principal::OwnerDecision { obstacle: &trigger.obstacle })?;
        cortex_core::channels::bind_session_tx(db, &credential, "fixture")?;
        cortex_core::recovery_context::generation_tx(db, &credential, "session_open", None)?;
        let (delivery,_) = recovery_context::delivery_tx(db,&credential)?;
        let entries = recovery_context::decision_inline(db, &task)?;
        let full = entries.iter().find(|a| a.id == "pq_long").unwrap();
        assert_eq!((&full.question,&full.answer),(&question,&answer));
        assert!(entries.iter().all(|a| a.id != "pq_huge"));
        recovery_context::record_decision_inline_tx(db,&task,&credential.channel_id,&delivery,&entries)?;
        let eligible = |db: &rusqlite::Transaction<'_>| recovery_context::owner_answer_delivered_completely(
            db,&task,&credential.channel_id,"pq_long");
        assert!(!eligible(db)?, "building a prompt alone is not transmission");
        db.execute("UPDATE capsule_deliveries SET state='transmitted' WHERE id=?", [&delivery])?;
        assert!(eligible(db)?);
        recovery_context::generation_tx(db,&credential,"observed_compaction",Some("fixture"))?;
        assert!(!eligible(db)?);
        let (delivery,_) = recovery_context::delivery_tx(db,&credential)?;
        recovery_context::record_decision_inline_tx(db,&task,&credential.channel_id,&delivery,&entries)?;
        db.execute("UPDATE capsule_deliveries SET state='transmitted' WHERE id=?", [&delivery])?;
        db.execute("UPDATE pending_questions SET answer_text='changed' WHERE id='pq_long'",[])?;
        assert!(!eligible(db)?);
        db.execute("UPDATE pending_questions SET answer_text=? WHERE id='pq_long'",[&answer])?;
        let refused = obstacles::coordinator_retry_decision_tx(db, &task, &credential.channel_id, "huge",
            &json!({"obstacle":trigger.obstacle,"owner_question_id":"pq_huge","refined_brief":"Remove it."}))
            .unwrap_err();
        assert!(format!("{refused:?}").contains("owner_decision_prior_answer_incomplete"), "{refused:?}");
        let brief = format!("Remove /v1/export from the local change, {decisive}.");
        let result = obstacles::coordinator_retry_decision_tx(db, &task, &credential.channel_id, "long",
            &json!({"obstacle":trigger.obstacle,"owner_question_id":"pq_long","refined_brief":brief}))?;
        assert_eq!(result["node"], "export");
        Ok(())
    })
    .unwrap();
    let retried = latest(&s, &task, "ASSIGNMENT_RETRIED");
    assert_eq!(
        (
            retried["decided_by"].as_str(),
            retried["owner_question_id"].as_str()
        ),
        (Some("coordinator"), Some("pq_long"))
    );
    assert_eq!(count(&s, &task, "ASSIGNMENT_RETRIED"), 1);
}

/// A dismissed (or resolved but still failing) access action is opened at most
/// twice; the third failure is technical with the missing access disclosed.
#[test]
fn a_dismissed_access_action_is_not_reopened_a_third_time() {
    let (_p, s, task) = started();
    for revision in 1..=3 {
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=?,plan_json='{\"tasks\":[],\"verification\":[]}' WHERE task_id=?",
                (revision, &task))?;
            let failed = json!({"assignment_outcome":"failed","report_ref":"r_aaaaaaaaaaaa","checks":[],"summary":"cannot open the PR",
                "blocker":{"kind":"missing_access","detail":"gh says: not logged into any GitHub hosts. Run gh auth login"}});
            db.execute("INSERT INTO runtime_nodes VALUES (?,?,'publish','worker-devops-engineer','PR','[]','[\".\"]','execution','failed',?,?)",
                (&task, revision, format!("asg-{revision}"), failed.to_string()))?;
            obstacles::classify_failed_tx(db, &task)?;
            if revision < 3 {
                assert!(obstacles::open_actions(db, &task)?.is_empty());
                assert!(obstacles::return_handoff_to_coordinator_tx(db, &task)?);
                let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [&task],
                    |r| Ok(cortex_core::ownership::OwnerEpoch { owner:r.get(0)?,epoch:r.get(1)? }))?;
                let channel = cortex_core::channels::issue_tx(db, &task, &owner,
                    cortex_core::channels::Principal::Handoff { node:"publish" })?;
                let decision = obstacles::coordinator_handoff_retry_tx(db, &task, &channel.channel_id,
                    &format!("confirm-{revision}"), &json!({"node":"publish","previous_assignment":format!("asg-{revision}"),
                        "objective":"PR","scope":["."],"owner_action_reason":"The required remote publication needs the owner's account access; local changes cannot create the requested remote result."}))?;
                assert_eq!(decision["status"], "waiting_access");
                db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [&channel.channel_id])?;
                db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id=?", [&channel.channel_id])?;
                let action = obstacles::open_actions(db, &task)?.pop().expect("an open action");
                lifecycle::event_tx(db, &task, "OWNER_ACTION_RESOLVED", json!({"id":action["id"],"how":"dismissed"}))?;
            }
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(count(&s, &task, "OWNER_ACTION_REQUIRED"), 2);
    let classified = latest(&s, &task, "FAILURE_CLASSIFIED");
    assert_eq!(
        (classified["class"].as_str(), classified["rule"].as_str()),
        (Some("technical"), Some("access_repeats"))
    );
    assert_eq!(classified["obstacle"], Value::Null);
    let checks = node_result(&s, &task, "asg-3")["checks"].clone();
    assert_eq!(checks[0]["name"], "Access to github not available");
    assert_eq!(checks[0]["outcome"], "unverified");
    assert_eq!(latest(&s, &task, "LOOP_BROKEN")["kind"], "missing_access");
}

/// AI-Frontier t_a1a28b962190 324515: a registry mirror's 429 is an outage wait, not
/// missing access, and the runtime ends that wait by time alone and retries.
#[test]
fn a_rate_limit_from_any_host_waits_instead_of_asking_for_access() {
    let blocker = json!({"kind":"missing_access","detail":"The dev Compose stack is not running: no containers exist and the afi-web-dev image is missing. Inside the guarded sandbox, `docker compose -f compose.dev.yml up -d` exited 1. The image pull returned 429 from mirror.gcr.io, and the local build fallback then failed with 'open /home/u/.docker/buildx/activity/x: read-only file system'. The owner needs to start the stack with `docker compose -f compose.dev.yml up -d`."});
    let found = obstacles::classify(&obstacles::Signals {
        blocker_kind: Some("missing_access".into()),
        blocker_detail: blocker["detail"].as_str().map(str::to_owned),
        ..Default::default()
    });
    assert_eq!(
        (found.class, found.rule),
        (obstacles::EXTERNAL_OUTAGE, "rate_limited_timer")
    );
    assert_eq!(
        (found.host.as_deref(), found.probe),
        (Some("mirror.gcr.io"), Some(obstacles::TIMER))
    );
    // A full disk is not a rate limit.
    let disk = obstacles::classify(&obstacles::Signals {
        blocker_kind: Some("tool_unavailable".into()),
        blocker_detail: Some("npm ci failed: Disk quota exceeded".into()),
        ..Default::default()
    });
    assert_eq!(disk.class, obstacles::TECHNICAL);

    let (_p, s, task) = started();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=3,plan_json='{\"tasks\":[],\"verification\":[]}' WHERE task_id=?", [&task])?;
        let failed = json!({"assignment_outcome":"failed","report_ref":"r_55dd1bc600a7","checks":[],"summary":"typecheck not run","blocker":blocker});
        db.execute("INSERT INTO runtime_nodes VALUES (?,3,'Typecheck_repair','worker-frontend-dev','T','[]','[\"apps/web\"]','execution','failed','asg-t',?)",
            (&task, failed.to_string()))?;
        obstacles::classify_failed_tx(db, &task)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(count(&s, &task, "OWNER_ACTION_REQUIRED"), 0);
    let wait = latest(&s, &task, "EXTERNAL_WAIT_STARTED");
    assert_eq!(
        (wait["host"].as_str(), wait["probe"].as_str()),
        (Some("mirror.gcr.io"), Some("timer"))
    );
    let id = wait["id"].as_str().unwrap().to_owned();
    let due = wait["next_check_at"].as_i64().unwrap();
    // The host is never probed: the runtime's failed (unsupported) probe still ends
    // the wait once its backoff elapsed, and the parked node is retried.
    assert!(s
        .write(|db| obstacles::record_recheck_tx(
            db,
            &task,
            &id,
            false,
            due,
            "outage probe destination unsupported"
        ))
        .unwrap());
    assert_eq!(
        latest(&s, &task, "EXTERNAL_WAIT_ENDED")["reason"],
        "backoff_elapsed"
    );
    assert_eq!(
        s.write(|db| obstacles::retry_unblocked_tx(db, &task))
            .unwrap(),
        vec!["Typecheck_repair".to_owned()]
    );
}

/// t_e8b28e435551 16136/16202: the same question with the same options is answered
/// from the record; the owner is not asked twice. Coordinator and worker routes.
#[test]
fn a_duplicate_question_returns_the_earlier_answer() {
    let p = Project::new();
    let s = p.open();
    let owner = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    let question = "Как поступить с планом спринта первой серии «Life Is Broken»?";
    let options = json!([
        "Исправить команду проверки перевода в t7 и отправить план на ещё одну проверку",
        "Завершить без нового плана спринта"
    ]);
    let asked = s
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING',revision=0 WHERE task_id='t'",
                [],
            )?;
            skill_proposals::request(
                db,
                &p.0,
                "t",
                "coord",
                "q1",
                &json!({"recommended":1,"question":question,"options":options}),
            )
        })
        .unwrap();
    assert_eq!(asked["state"], "WAITING_USER");
    let id = asked["question_id"].as_str().unwrap().to_owned();
    s.write(|db| {
        assert!(waits::answer_tx(
            db,
            "t",
            &id,
            "Исправить команду проверки перевода в t7 и отправить план на ещё одну проверку",
            "text",
            None
        )?);
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    // The full proposition and the ordered options match exactly.
    let again = s
        .write(|db| {
            skill_proposals::request(
                db,
                &p.0,
                "t",
                "coord",
                "q2",
                &json!({"question":question,"recommended":1,"options":options}),
            )
        })
        .unwrap();
    assert_eq!(again["outcome"], "refused");
    assert_eq!(again["error"], "question_already_answered");
    assert_eq!(again["question_id"], json!(id));
    assert_eq!(
        again["answer"],
        "Исправить команду проверки перевода в t7 и отправить план на ещё одну проверку"
    );
    s.read(|db| {
        let open: i64 = db.query_row(
            "SELECT count(*) FROM pending_questions WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(open, 1);
        let state: String = db.query_row(
            "SELECT state FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(state, "PLANNING");
        Ok(())
    })
    .unwrap();
    assert_eq!(latest(&s, "t", "LOOP_BROKEN")["kind"], "owner_question");

    // A worker asking the same question gets the same answer and opens no wait.
    let reply = s
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-backend-dev','Work','[]','[\"src\"]','execution','running','assignment',NULL)", [])?;
            let c = cortex_core::channels::issue_tx(db, "t", &owner, cortex_core::channels::Principal::Worker { assignment: "assignment" })?;
            cortex_core::channels::bind_session_tx(db, &c, "engine")?;
            waits::request_tx_bound(db, "t", &c.channel_id, "wq", &[waits::QuestionForm {
                question: question.into(), description: None,
                options: options.as_array().unwrap().clone(),
            }])
        })
        .unwrap();
    assert_eq!(reply["error"], "question_already_answered");
    assert_eq!(reply["status"], "answered");
    assert_eq!(count(&s, "t", "WORKER_WAIT_CHANGED"), 0);

    // An owner message opens a new window: the question may be asked again.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"text":"I changed my mind about t7"}),
        )?;
        let asked = skill_proposals::request(
            db,
            &p.0,
            "t",
            "coord",
            "q3",
            &json!({"recommended":1,"question":question,"options":options}),
        )?;
        assert_eq!(asked["state"], "WAITING_USER");
        Ok(())
    })
    .unwrap();
}

#[test]
fn mixed_question_batches_preserve_reused_answers_on_both_entry_points() {
    let p = Project::new();
    let s = p.open();
    let owner = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
        let ask = |key, args: Value| skill_proposals::request(db, &p.0, "t", "coord", key, &args);
        let color = json!({"question":"Which color?","options":["Red","Blue"],"topic":"Color","recommended":1});
        let old = ask("old", color.clone())?;
        let old_id = old["question_id"].as_str().unwrap();
        assert!(waits::answer_tx(db, "t", old_id, "Blue", "text", None)?);
        let batch = ask("batch", json!({"questions":[
            {"question":"Which size?","options":["Small","Large"],"recommended":1},
            color,
            {"question":"Which finish?","options":["Gloss","Matte"],"recommended":1}
        ]}))?;
        assert_eq!(batch["state"], "WAITING_USER");
        assert_eq!(batch["answers"][0]["question_id"], old_id);
        assert_eq!(batch["answers"][0]["index"], 1);
        assert_eq!(batch["answers"][0]["answer"], "Blue");
        let new_ids = batch["question_ids"].as_array().unwrap();
        assert_eq!(new_ids.len(), 2);
        assert!(!new_ids.iter().any(|id| id == old_id));
        assert!(waits::answer_tx(db, "t", new_ids[0].as_str().unwrap(), "Large", "text", None)?);
        assert_eq!(skill_proposals::continuation(db, "t", "coord", false)?.as_deref(), Some("open"));
        let pending = cortex_core::recovery_context::snapshot(db, "t")?;
        assert!(pending["latest_mixed_question_batch"].is_null());
        assert!(waits::answer_tx(db, "t", new_ids[1].as_str().unwrap(), "Matte", "text", None)?);
        let completed = cortex_core::recovery_context::snapshot(db, "t")?;
        let answers = completed["latest_mixed_question_batch"].as_array().unwrap();
        assert_eq!(answers.iter().map(|a| a["answer"].as_str().unwrap()).collect::<Vec<_>>(), ["Large","Blue","Matte"]);
        let continuation = skill_proposals::continuation(db, "t", "coord", true)?.unwrap();
        assert!(continuation.contains("Blue") && continuation.contains("Large") && continuation.contains("Matte"));

        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-backend-dev','Work','[]','[\"src\"]','execution','running','assignment',NULL)", [])?;
        let c = cortex_core::channels::issue_tx(db, "t", &owner, cortex_core::channels::Principal::Worker { assignment: "assignment" })?;
        cortex_core::channels::bind_session_tx(db, &c, "engine")?;
        let forms = [
            waits::QuestionForm {question: "Which label?".into(), description: None, options: vec![json!("A"), json!("B")]},
            waits::QuestionForm {question: "Which color?".into(), description: None, options: vec![json!("Red"), json!("Blue")]},
        ];
        let topics = [None, Some("Color".into())];
        let reply = waits::request_tx_bound_topics(db, "t", &c.channel_id, "worker-batch", &forms, &topics)?;
        assert_eq!(reply["status"], "waiting_for_answer");
        assert_eq!(reply["complete"], false);
        assert_eq!(reply["answers"][0]["answer"], "Blue");
        assert_eq!(reply["questions"].as_array().unwrap().len(), 1);
        assert_eq!(waits::question_replay_tx(db, "t", &c.channel_id, "worker-batch", &forms, &topics)?, Some(reply.clone()));
        assert!(waits::claim_tx(db, "t", "assignment", "engine")?.is_none());
        let fresh = reply["question_id"].as_str().unwrap();
        assert_ne!(fresh, old_id);
        let original_author: String = db.query_row(
            "SELECT json_extract(payload_json,'$.asked_by') FROM runtime_events
             WHERE task_id='t' AND type='USER_QUESTION_REQUESTED' AND json_extract(payload_json,'$.question_id')=?",
            [old_id], |r|r.get(0))?;
        assert_eq!(original_author, "coordinator");
        let wait = waits::current_tx(db, "t", "assignment")?.unwrap();
        assert_eq!(wait["asked_by"], "backend-dev");
        assert_eq!(wait["question_id"], fresh);
        assert!(waits::answer_tx(db, "t", fresh, "B", "text", None)?);
        let claim = waits::claim_tx(db, "t", "assignment", "engine")?.unwrap();
        assert_eq!(claim["answer"][0]["question_id"], fresh);
        assert_eq!(claim["answer"][0]["answer"], "B");
        assert_eq!(claim["answer"][1]["question_id"], old_id);
        assert_eq!(claim["answer"][1]["answer"], "Blue");
        assert!(waits::claim_tx(db, "t", "assignment", "engine")?.is_none());
        Ok(())
    }).unwrap();
}

fn findings(items: &[(&str, &str)]) -> Value {
    json!(items
        .iter()
        .map(|(file, fix)| json!({"node":"ru-deploy-guide","files":[file],"cross_cutting":false,"fix":fix}))
        .collect::<Vec<_>>())
}

/// One plan revision with an implementing node and its completed review `n`.
fn review_round(s: &Store, task: &str, revision: i64, n: i64, digest: &str, found: &Value) {
    s.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}'
            WHERE task_id=? AND revision=? AND node_id GLOB '_fix_*' AND status='pending'",(task,revision))?;
        let plan = json!({"tasks":[{"id":"ru-deploy-guide","role":"worker-technical-writer","objective":"Guide",
            "dependencies":[],"scope":["docs"]}],"verification":[["make","docs"]]});
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=?,review_cycle=?,plan_json=? WHERE task_id=?",
            (revision, n, plan.to_string(), task))?;
        db.execute("INSERT OR IGNORE INTO runtime_nodes VALUES (?,?,'ru-deploy-guide','worker-technical-writer','Guide','[]','[\"docs\"]','execution','completed',?,'{}')",
            (task, revision, format!("w{revision}")))?;
        let result = json!({"verdict":"REQUEST_CHANGES","report_ref":format!("r{revision}{n}"),
            "project_digest":digest.repeat(64),"findings":found});
        db.execute("INSERT INTO runtime_nodes VALUES (?,?,?,'worker-code-reviewer','Review','[]','[\"**\"]','review','completed',?,?)",
            (task, revision, format!("_review_{n}"), format!("rv{revision}{n}"), result.to_string()))?;
        lifecycle::event_tx(db, task, "REVIEW_PACKET", json!({
            "assignment_ref":format!("rv{revision}{n}"),"packet":{"changed_files":{"files":found.as_array().unwrap().iter()
                .flat_map(|finding| finding["files"].as_array().unwrap())
                .map(|path| json!({"path":path,"required":true})).collect::<Vec<_>>()}},
        }))?;
        lifecycle::event_tx(db, task, "REVIEW_STARTED",
            json!({"assignment_ref":format!("rv{revision}{n}"),"revision_digest":digest.repeat(64)}))?;
        review::advance_tx(db, task)?;
        if lifecycle::automatic::owed(db, task)?.is_some_and(|o| o.evidence["reason"] == "review_findings_require_coordinator") {
            support::authorize_review_repair(db,task)?;
        }
        Ok(())
    })
    .unwrap();
}

fn fixes(s: &Store, task: &str, revision: i64) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id LIKE '\\_fix\\_%' ESCAPE '\\'",
            (task, revision),
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

/// The same findings in a new plan revision stop the fix cycle (no fresh budget per
/// revision): `REVIEW_NO_PROGRESS` across revisions and `LOOP_OBSERVED`.
#[test]
fn identical_findings_across_revisions_break_instead_of_cycling() {
    let (_p, s, task) = started();
    let same = findings(&[(
        "docs/ru/deployment.md",
        "Keep ingress and writers isolated while validating restoration.",
    )]);
    review_round(&s, &task, 1, 1, "a", &same);
    assert_eq!(fixes(&s, &task, 1), 1);
    // A continuation planned a new revision; its first review repeats the findings
    // (only spacing and case differ).
    let reworded = findings(&[(
        "docs/ru/deployment.md",
        "keep ingress  and writers isolated while validating restoration.",
    )]);
    review_round(&s, &task, 2, 1, "b", &reworded);
    assert_eq!(fixes(&s, &task, 2), 0);
    let stop = latest(&s, &task, "REVIEW_NO_PROGRESS");
    assert_eq!(stop["reason"], "repeated_findings");
    assert_eq!(
        (
            stop["across_revisions"].as_bool(),
            stop["previous_revision"].as_i64()
        ),
        (Some(true), Some(1))
    );
    let observed = observed(&s, &task, "review_findings");
    assert_eq!(
        (observed["kind"].as_str(), observed["count"].as_i64()),
        (Some("review_findings"), Some(2))
    );
    assert_eq!(observed["key"], stop["key"]);
    assert_eq!(
        latest(&s, &task, "AUTOMATIC_CONTINUATION")["reason"],
        "review_no_progress"
    );
}

/// Business t_d530de978253 and cortex t_fc045ba2 (2026-11-22): after three
/// change-requesting reviews in the lineage, a new revision gets a further fix round
/// while its review raises a problem no earlier review raised (even more of them),
/// and is refused once every finding was already raised before.
#[test]
fn new_problems_still_allow_rounds_and_repeated_ones_stop() {
    let (_p, s, task) = started();
    let f = |n: usize, tag: &str| {
        findings(
            &(0..n)
                .map(|i| {
                    (
                        "docs/ru/deployment.md",
                        Box::leak(
                            format!("{tag} step {i}: gate it on its exit status").into_boxed_str(),
                        ) as &str,
                    )
                })
                .collect::<Vec<_>>(),
        )
    };
    review_round(&s, &task, 1, 1, "a", &f(5, "bootstrap"));
    review_round(&s, &task, 1, 2, "b", &f(2, "restore"));
    // The third review raises yet another problem: the cycle counter restarts instead of
    // stopping, because only the same problem coming back reaches the limit.
    review_round(&s, &task, 1, 3, "c", &f(6, "rollback"));
    assert_eq!(fixes(&s, &task, 1), 3);
    assert_eq!(count(&s, &task, "TARGETED_REVIEW_REPAIR_ASSIGNED"), 3);
    let reset = latest(&s, &task, "REVIEW_CYCLE_RESET");
    assert_eq!(
        (reset["revision"].as_i64(), reset["base"].as_i64()),
        (Some(1), Some(3))
    );
    // The fourth review of the revision is the first since the restart.
    review_round(&s, &task, 1, 4, "d", &f(1, "cleanup"));
    assert_eq!(fixes(&s, &task, 1), 4);
    assert_eq!(count(&s, &task, "TARGETED_REVIEW_REPAIR_ASSIGNED"), 4);
    // Revision 2: new problems, one fix round each, even when there are more of them.
    review_round(&s, &task, 2, 1, "d", &f(4, "count"));
    assert_eq!(fixes(&s, &task, 2), 1);
    assert_eq!(
        latest(&s, &task, "REVIEW_CHANGES_REQUESTED")["review"],
        "_review_1"
    );
    review_round(&s, &task, 2, 2, "e", &f(6, "schema"));
    assert_eq!(fixes(&s, &task, 2), 2);
    // Only problems an earlier review already raised: the lineage budget refuses.
    let continuations = count(&s, &task, "AUTOMATIC_CONTINUATION");
    review_round(&s, &task, 3, 1, "f", &f(2, "bootstrap"));
    assert_eq!(fixes(&s, &task, 3), 0);
    assert_eq!(
        count(&s, &task, "AUTOMATIC_CONTINUATION"),
        continuations + 1
    );
    assert_eq!(
        latest(&s, &task, "AUTOMATIC_CONTINUATION")["reason"],
        "review_cycle_limit"
    );
    let observed = observed(&s, &task, "review_cycle");
    assert_eq!(
        (
            observed["kind"].as_str(),
            observed["findings"].as_i64(),
            observed["previous_findings"].as_i64()
        ),
        (Some("review_cycle"), Some(2), Some(6))
    );
}

#[test]
fn coordinator_batch_retains_decision_context_until_and_after_answers() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    let question = "The staged release passed its local checks. Compare `./checks/stage.md`.\n\nDeploy to staging?";
    let other = "Production still runs the current release.\n\nKeep it running?";
    let args = json!({"questions":[
        {"question":question,"options":[{"label":"Deploy","detail":"Replace the staging release"},"Wait"],"recommended":1},
        {"question":other,"options":["Keep running","Stop"],"recommended":1}
    ]});
    let ids = store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                [],
            )?;
            let receipt = skill_proposals::request(db, &project.0, "t", "coord", "ask", &args)?;
            assert_eq!(receipt["state"], "WAITING_USER");
            Ok(serde_json::from_value::<Vec<String>>(
                receipt["question_ids"].clone(),
            )?)
        })
        .unwrap();
    drop(store);

    let store = project.open();
    store
        .write(|db| {
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::WaitingUser);
            for (id, expected) in ids.iter().zip([question, other]) {
                let (text, status): (String, String) = db.query_row(
                    "SELECT text,status FROM pending_questions WHERE id=?",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(text, expected);
                assert_eq!(status, "open");
            }
            let first = &ids[0];
            assert!(waits::answer_tx(db, "t", first, "Deploy", "text", None)?);
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::WaitingUser);
            assert!(waits::answer_tx(
                db,
                "t",
                &ids[1],
                "Keep running",
                "text",
                None,
            )?);
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
            Ok(())
        })
        .unwrap();
    drop(store);

    project
        .open()
        .read(|db| {
            let answers = cortex_core::recovery_context::owner_answers(db, "t")?;
            assert_eq!(answers.len(), 2);
            assert_eq!(answers[0].id, ids[1]);
            assert_eq!(answers[0].question, other);
            assert_eq!(answers[0].answer, "Keep running");
            assert_eq!(answers[1].id, ids[0]);
            assert_eq!(answers[1].question, question);
            assert_eq!(answers[1].answer, "Deploy");
            Ok(())
        })
        .unwrap();
}

#[test]
fn question_reuse_requires_exact_text_options_and_topic() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        let question = "Нужно включить публикацию в stage?";
        let options = vec![
            json!({"label":"Да","detail":"Для тестового окружения"}),
            json!("Нет"),
        ];
        let q = skill_proposals::request(
            db,
            &p.0,
            "t",
            "coord",
            "first",
            &json!({"question":question,"options":options,"topic":"stage","recommended":1}),
        )?;
        let id = q["question_id"].as_str().unwrap();
        assert!(waits::answer_tx(db, "t", id, "Да", "text", None)?);
        let find = |q: &str, options: Vec<Value>, topic| {
            waits::answered_question_tx(
                db,
                "t",
                &waits::QuestionForm {
                    question: q.into(),
                    description: None,
                    options,
                },
                topic,
            )
        };
        assert_eq!(
            find(question, options.clone(), Some("stage"))?,
            Some((id.into(), "Да".into()))
        );
        assert!(find(
            "Нужно не включить публикацию в stage?",
            options.clone(),
            Some("stage")
        )?
        .is_none());
        assert!(find(
            "Нужно включить публикацию в production?",
            options.clone(),
            Some("stage")
        )?
        .is_none());
        assert!(find(question, options.clone(), Some("production"))?.is_none());
        assert!(find(question, options.clone(), None)?.is_none());
        assert!(find(question, vec![json!("Да"), json!("Нет")], Some("stage"))?.is_none());
        assert!(find(
            question,
            vec![options[0].clone(), json!("Отложить")],
            Some("stage")
        )?
        .is_none());
        assert!(find(question, options.into_iter().rev().collect(), Some("stage"))?.is_none());
        let ctx = cortex_core::recovery_context::snapshot(db, "t")?;
        assert_eq!(ctx["owner_decisions_so_far"]["answers"][0]["answer"], "Да");
        let changed = skill_proposals::request(
            db,
            &p.0,
            "t",
            "coord",
            "negated",
            &json!({
                "question":"Нужно не включить публикацию в stage?",
                "options":[{"label":"Да","detail":"Для тестового окружения"},"Нет"],
                "topic":"stage","recommended":1,
            }),
        )?;
        assert_eq!(changed["state"], "WAITING_USER");
        assert_ne!(changed["question_id"], id);
        Ok(())
    })
    .unwrap();
}

#[test]
fn twelfth_review_can_repair_only_the_affected_nodes_without_a_new_plan() {
    use lifecycle::{automatic, completion};

    let (_p, store, task) = started();
    for revision in 17..28 {
        review_round(
            &store,
            &task,
            revision,
            1,
            "a",
            &findings(&[(
                &format!("docs/step-{revision}.md"),
                "Document the exit code",
            )]),
        );
    }
    assert_eq!(count(&store, &task, "TARGETED_REVIEW_REPAIR_ASSIGNED"), 11);
    let verification = json!([["make", "docs"], ["make", "examples"]]);
    let guidance = "The examples use a different default from the guide. Compare both against the shipped configuration and check a fresh installation.".repeat(8);
    let guidance = guidance.as_str();
    store.write(|db| {
        let nodes = [("guide", "docs"), ("examples", "samples"), ("independent", "assets")];
        let plan = json!({"tasks":nodes.iter().map(|(id, scope)| json!({
            "id":id,"role":"worker-general","objective":id,"scope":[scope],"dependencies":[]
        })).collect::<Vec<_>>(),"verification":verification});
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=28,review_cycle=1,plan_json=? WHERE task_id=?",
            (plan.to_string(), &task))?;
        lifecycle::event_tx(db, &task, "PLAN_ACCEPTED", json!({"revision":28,"plan":plan}))?;
        for (id, scope) in nodes {
            db.execute("INSERT INTO runtime_nodes VALUES (?,28,?,'worker-general',?,'[]',?,'execution','completed',?,?)",
                (&task,id,id,json!([scope]).to_string(),format!("w-{id}"),
                    json!({"report_ref":format!("report-{id}"),"objective_status":"complete"}).to_string()))?;
        }
        let result = json!({"verdict":"REQUEST_CHANGES","report_ref":"r_aaaaaaaaaa28",
            "project_digest":"b".repeat(64),"findings":[
                {"node":"guide","files":["docs/deploy.md"],"cross_cutting":false,"fix":"Correct the default port"},
                {"node":"guide","files":["docs/deploy.md"],"cross_cutting":false,"fix":"Document the local override"},
                {"node":"examples","files":["samples/settings.toml"],"cross_cutting":false,"fix":"Use the shipped port"}
            ]});
        db.execute("INSERT INTO runtime_nodes VALUES (?,28,'_review_1','worker-code-reviewer','Review',
            '[\"guide\",\"examples\",\"independent\"]','[\"**\"]','review','completed','rv28',?)",
            (&task, result.to_string()))?;
        lifecycle::event_tx(db, &task, "REVIEW_PACKET", json!({"assignment_ref":"rv28",
            "packet":{"changed_files":{"files":[{"path":"docs/deploy.md","required":true},
                {"path":"samples/settings.toml","required":true}]}}}))?;
        lifecycle::event_tx(db, &task, "REVIEW_STARTED",
            json!({"assignment_ref":"rv28","revision":28,"revision_digest":"b".repeat(64)}))?;
        lifecycle::event_tx(db, &task, "WORKER_COMPLETED",
            json!({"assignment_ref":"rv28","attempt_id":"review-attempt","result":result}))?;
        review::advance_tx(db, &task)?;
        let decision = automatic::owed(db, &task)?.expect("review recovery decision");
        assert_eq!(decision.evidence["reason"], "review_cycle_limit");
        assert_eq!(decision.evidence["review_recovery"]["revision"], 28);
        assert_eq!(decision.evidence["review_recovery"]["review"], "_review_1");
        assert_eq!(decision.evidence["review_recovery"]["report_ref"], "r_aaaaaaaaaa28");
        assert!(decision.evidence["available_recovery_strategies"].as_array().unwrap()
            .contains(&json!("targeted_repair")));
        assert!(automatic::resume_tx(db, &task, decision.event)?.is_none());
        support::coordinator_selects_strategy(db, &task, "targeted_repair", guidance)?;
        let chosen = automatic::owed(db, &task)?.expect("accepted strategy");
        assert_eq!(chosen.evidence["strategy"], "targeted_repair");
        db.execute_batch("SAVEPOINT changed_requirements")?;
        lifecycle::event_tx(db, &task, "USER_STEERING",
            json!({"revision":28,"message":"Use a different deployment profile"}))?;
        let stale = automatic::resume_tx(db, &task, chosen.event)?.expect("return to planning");
        assert_eq!(stale["targeted_repair_withdrawn"], true);
        assert_eq!(domain::task_tx(db, &task)?, (TaskState::Planning, 28));
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id=?
            AND revision=28 AND status='pending'", [&task], |r| r.get::<_, i64>(0))?, 0);
        db.execute_batch("ROLLBACK TO changed_requirements; RELEASE changed_requirements")?;
        automatic::resume_tx(db, &task, chosen.event)?.expect("resume targeted repair");
        assert_eq!(domain::task_tx(db, &task)?, (TaskState::Executing, 28));
        assert!(automatic::resume_tx(db, &task, chosen.event)?.is_none());
        Ok(())
    }).unwrap();
    assert_eq!(observed(&store, &task, "review_cycle")["count"], 12);
    assert_eq!(count(&store, &task, "PLAN_ACCEPTED"), 1);
    assert_eq!(count(&store, &task, "TARGETED_REVIEW_REPAIR_ASSIGNED"), 12);
    assert_eq!(fixes(&store, &task, 28), 2);
    store.write(|db| {
        for (id, file, other) in [
            ("_fix_1_guide", "docs/deploy.md", "samples/settings.toml"),
            ("_fix_1_examples", "samples/settings.toml", "docs/deploy.md"),
        ] {
            let objective: String = db.query_row(
                "SELECT objective FROM runtime_nodes WHERE task_id=? AND revision=28 AND node_id=?
                 AND stage='execution' AND status='pending' AND json_extract(dependencies_json,'$[0]')='_review_1'",
                (&task, id), |r| r.get(0))?;
            assert!(objective.contains(guidance), "{objective}");
            assert!(objective.contains(file) && !objective.contains(other), "{objective}");
        }
        let retained: String = db.query_row(
            "SELECT json_extract(result_json,'$.report_ref') FROM runtime_nodes
             WHERE task_id=? AND revision=28 AND node_id='independent'
               AND status='completed' AND assignment_ref='w-independent'",
            [&task], |r| r.get(0))?;
        assert_eq!(retained, "report-independent");
        let checks: String = db.query_row(
            "SELECT json_extract(plan_json,'$.verification') FROM runtime_tasks WHERE task_id=?",
            [&task], |r| r.get(0))?;
        assert_eq!(checks, verification.to_string());
        // The next boundary is independent review, even on the same revision.
        assert_eq!(db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id=?
            AND revision=28 AND stage='execution' AND status='pending'", [&task])?, 2);
        completion::add_review_tx(db, &task, &completion::EvidenceSnapshot::default())?;
        assert_eq!(domain::task_tx(db, &task)?, (TaskState::Reviewing, 28));
        let dependencies: String = db.query_row(
            "SELECT dependencies_json FROM runtime_nodes WHERE task_id=? AND revision=28
             AND node_id='_review_2' AND role='worker-code-reviewer' AND status='pending'",
            [&task], |r| r.get(0))?;
        let dependencies: Vec<String> = serde_json::from_str(&dependencies)?;
        for id in ["_fix_1_guide", "_fix_1_examples"] {
            assert!(dependencies.iter().any(|dep| dep == id));
        }
        Ok(())
    }).unwrap();
    assert_eq!(count(&store, &task, "VERIFICATION_PASSED"), 0);
}

#[test]
fn revision_28_repairs_files_and_evidence_together_then_scopes_the_fourth_review() {
    revision_28_recovery(false);
}

#[test]
fn historical_commands_do_not_block_targeted_repair() {
    revision_28_recovery(true);
}

fn revision_28_recovery(historical: bool) {
    use lifecycle::{automatic, completion, event_tx, plan, reconciliation};

    let (_p, store, task) = started();
    // Nine prior requests and three in revision 28 reach both limits together.
    for revision in 18..27 {
        review_round(
            &store,
            &task,
            revision,
            1,
            "a",
            &findings(&[(&format!("docs/part-{revision}.md"), "Describe the input")]),
        );
    }
    let parts: Vec<_> = (1..=13).map(|i| format!("part{i}")).collect();
    let checks: Vec<_> = parts
        .iter()
        .map(|id| json!(["cargo", "test", id]))
        .collect();
    let mut outcomes: Vec<_> = parts
        .iter()
        .map(|id| json!({"id":id,"statement":format!("The package contains {id}")}))
        .collect();
    outcomes.push(json!({"id":"index","statement":"The index and its reader agree"}));
    for id in ["publish", "announce"] {
        outcomes.push(json!({"id":id,"statement":format!("Complete {id}"),
            "deferred":"Requires the verified package","after_verification":true}));
    }
    let files = ["src/index.rs", "src/reader.rs"];
    let guidance = "The writer and reader use different offsets. Verify their round trip against the same indexed package.";
    store.write(|db| {
        // The previous review approved the parts. Plan intake binds their exact edition.
        let prior = json!({"tasks":[{"id":"parts","scope":["src"],"delivers":parts}],
            "outcomes":outcomes,"verification":checks});
        db.execute("UPDATE runtime_tasks SET state='PLANNING',revision=27,plan_json=? WHERE task_id=?",
            (prior.to_string(), &task))?;
        db.execute("INSERT INTO reports VALUES ('r_aaaaaaaaaa27',?,'report','review27.md','now')", [&task])?;
        db.execute("INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes)
            VALUES ('r_aaaaaaaaaa27','Review','Parts','reviewer','now',?,1)", ["d".repeat(64)])?;
        let approval = json!({"verdict":"APPROVE","report_ref":"r_aaaaaaaaaa27","report_digest":"d".repeat(64),
            "goal_coverage":parts.iter().map(|id| json!({"id":id,"delivered":true})).collect::<Vec<_>>()});
        db.execute("INSERT INTO runtime_nodes VALUES (?,27,'_review_1','worker-code-reviewer','Review',
            '[]','[\"**\"]','review','completed','approved27',?)", (&task,approval.to_string()))?;
        let carried = plan::carry_forward_candidates(db, &task)?;
        assert_eq!(carried.len(), 13);
        let proposal = json!({"outcomes":outcomes,"carried_outcomes":carried,
            "verification":checks,"verification_requires_outcomes":["index"],"tasks":[
                {"id":"format","role":"explorer","objective":"Inspect the format","scope":["docs"],
                    "read_only":true,"dependencies":[],"competencies":["backend"]},
                {"id":"samples","role":"explorer","objective":"Inspect the examples","scope":["examples"],
                    "read_only":true,"dependencies":[],"competencies":["testing"]},
                {"id":"writer","role":"general","objective":"Implement the index and reader","scope":files,
                    "dependencies":["format","samples"],"competencies":["backend"],"delivers":["index"]}
            ]});
        if historical {
            for revision in 1..=7 {
                let assignment=format!("old-{revision}");
                event_tx(db,&task,"ASSIGNMENT_CREATED",json!({"revision":revision,"assignment_ref":assignment}))?;
                db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,assignment_id,owner_epoch,issued_at,revoked_at)
                    VALUES (?1,?1,?2,'thread','worker',?1,?1,1,'now','now')",(&assignment,&task))?;
                db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
                    VALUES (?1,?2,?1,'worker-backend-dev','ready','terminated',?1,1,'now','now')",(&assignment,&task))?;
                db.execute("INSERT INTO capacity_reservations VALUES (?1,'engine',?2,?1,?1,'worker','released','now','now','process_exited')",(&assignment,&task))?;
                db.execute("INSERT INTO runtime_requests VALUES (?,'same-key',?,'outside_command','-',?)",
                    (&task,&assignment,json!({"settled":true,"complete":false,"failure":"outcome_not_recorded","outcome_unknown":true,"tool_call_ref":assignment}).to_string()))?;
            }
        }
        // The first recovery now happens on the first review. Settle the
        // older commands before entering the current revision, preserving
        // their exact uncertain receipts for every subsequent consultation.
        if historical {
            assert_eq!(automatic::settle_unknown_effects_tx(db, &task)?.len(), 7);
        }
        plan::accept_tx(db, &task, "coordinator", "plan28", &proposal)?;
        let snapshot = completion::EvidenceSnapshot {
            project_digest:Some("0".repeat(64)), ..Default::default()
        };
        completion::execution_baseline_tx(db, &task, &snapshot)?;
        let complete = |node: &str, report: &str| -> cortex_core::CoreResult<()> {
            let result = json!({"report_ref":report,"objective_status":"complete","checks":[]});
            assert_eq!(db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref=?,result_json=?
                WHERE task_id=? AND revision=28 AND node_id=? AND status='pending' AND stage='execution'",
                (format!("w-{node}"),result.to_string(),&task,node))?, 1);
            Ok(())
        };
        complete("format", "r_aaaaaaaaaa01")?;
        complete("samples", "r_aaaaaaaaaa02")?;
        complete("writer", "r_aaaaaaaaaa03")?;
        let mixed = json!([
            {"node":"writer","files":[files[0]],"cross_cutting":false,"fix":"Store absolute offsets"},
            {"node":"writer","files":[files[1]],"cross_cutting":false,"fix":"Read absolute offsets"},
            {"type":"evidence","node":"writer","files":[],"cross_cutting":false,
             "report_ref":"r_aaaaaaaaaa03","fix":"Show a round trip for all thirteen parts"}
        ]);
        for cycle in 1..=4 {
            let review_node = format!("_review_{cycle}");
            let assignment = format!("review28-{cycle}");
            let digest = cycle.to_string().repeat(64);
            let hashes = files.map(|path| (path.to_owned(), digest.clone())).into_iter().collect();
            for path in files {
                event_tx(db, &task, "NATIVE_PROJECT_WRITTEN", json!({"path":path,"sha256":digest}))?;
            }
            completion::add_review_tx(db, &task, &snapshot)?;
            assert_eq!(domain::task_tx(db, &task)?, (TaskState::Reviewing, 28));
            assert_eq!(db.execute("UPDATE runtime_nodes SET status='running',assignment_ref=? WHERE task_id=?
                AND revision=28 AND node_id=? AND role='worker-code-reviewer' AND status='pending'",
                (&assignment,&task,&review_node))?, 1);
            let mut packet = reconciliation::review_packet_tx(db, &task, &review_node, None, None, &hashes)?;
            completion::mark_reviewed_before(db, &task, &assignment, &mut packet)?;
            if cycle == 4 {
                let scope = &packet["rereview"];
                assert_eq!(scope["prior_reviews"][0]["review_node"], "_review_3");
                assert_eq!(scope["prior_findings"].as_array().unwrap().len(), 3);
                assert_eq!(scope["prior_findings"][2]["id"], "28:_review_3:3");
                assert_eq!(scope["prior_findings"][2]["type"], "evidence");
                let delta = scope["delta"]["paths"].as_array().unwrap();
                assert_eq!(delta.len(), 2);
                for (entry, path) in delta.iter().zip(files) {
                    assert_eq!(entry["path"], path);
                    assert_eq!(entry["reason"], "previous_finding");
                    assert_eq!(entry["previous_sha256"], "3".repeat(64));
                    assert_eq!(entry["current_sha256"], digest);
                }
                // A new problem after the delta review returns to the coordinator.
                // Neither a new plan nor a route change was chosen by the runtime.
                assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id=?
                    AND revision=28 AND stage='execution' AND status!='completed'", [&task],
                    |row| row.get::<_,i64>(0))?, 0);
            }
            event_tx(db, &task, "REVIEW_PACKET", json!({"assignment_ref":assignment,"packet":packet}))?;
            event_tx(db, &task, "REVIEW_STARTED",
                json!({"assignment_ref":assignment,"revision":28,"revision_digest":digest}))?;
            let findings = if cycle == 4 {
                json!([{"node":"writer","files":[files[0]],"cross_cutting":false,"fix":"Reject a truncated offset table"},
                    {"node":"writer","files":[files[1]],"cross_cutting":false,"fix":"Check bounds before reading an offset"}])
            } else if cycle == 3 { mixed.clone() } else {
                json!([{"node":"writer","files":[files[0]],"cross_cutting":false,
                    "fix":if cycle==1 {"Check the header"} else {"Reject missing entries"}}])
            };
            let result = json!({"verdict":"REQUEST_CHANGES","report_ref":format!("r_bbbbbbbbbbb{cycle}"),
                "project_digest":digest,"findings":findings});
            db.execute("UPDATE runtime_nodes SET status='completed',result_json=? WHERE task_id=? AND assignment_ref=?",
                (result.to_string(),&task,&assignment))?;
            event_tx(db, &task, "WORKER_COMPLETED",
                json!({"assignment_ref":assignment,"attempt_id":format!("x{cycle}"),"result":result}))?;
            review::advance_tx(db, &task)?;
            if cycle < 3 { support::authorize_review_repair(db,&task)?; }
            let fix = format!("_fix_{cycle}_writer");
            if cycle == 4 {
                let next = automatic::owed(db, &task)?.expect("new review must have its own decision");
                assert_eq!(next.evidence["strategy_owner"],"coordinator");
                assert_eq!(next.evidence["review_recovery"]["review"],"_review_4");
                assert_eq!(next.evidence["review_recovery"]["finding_count"],2);
                assert_eq!(next.evidence["previous_decisions"][0]["reason"],guidance);
                assert_eq!(next.evidence["previous_decisions"][0]["strategy"],"targeted_repair");
                assert_eq!(domain::task_tx(db, &task)?, (TaskState::Recovering,28));
                break;
            }
            if cycle == 3 {
                let decision = automatic::owed(db, &task)?.expect("review recovery decision");
                let packet = &decision.evidence["review_recovery"];
                assert_eq!(packet["review"], "_review_3");
                assert_eq!(packet["findings"], mixed);
                if historical {
                    use cortex_core::scheduler;
                    // Reproduce older versions that carried all seven commands
                    // into each refusal, then restore their exact provenance.
                    db.execute_batch("SAVEPOINT old_version")?;
                    for attempt in 1..=automatic::CONSULTATION_ATTEMPT_LIMIT {
                        db.execute("UPDATE trusted_channels SET assignment_id='unbound'
                            WHERE task_id=? AND channel_id LIKE 'old-%'", [&task])?;
                        support::legacy_coordinator_selects_strategy(db,&task,"targeted_repair",guidance)?;
                        assert!(!automatic::recover_targeted_decision_tx(db,&task)?);
                        db.execute("UPDATE trusted_channels SET assignment_id=channel_id
                            WHERE task_id=? AND channel_id LIKE 'old-%'", [&task])?;
                        let before=domain::task_tx(db,&task)?;
                        assert_eq!(before.0,if attempt==4 {TaskState::Paused} else {TaskState::Recovering});
                        db.execute_batch("SAVEPOINT changed")?;
                        db.execute("INSERT INTO runtime_requests VALUES (?,'same-key','live','outside_command','-',?)",
                            (&task,json!({"settled":false,"complete":false,"outcome_unknown":true}).to_string()))?;
                        assert!(!automatic::recover_targeted_decision_tx(db,&task)?);
                        db.execute_batch("ROLLBACK TO changed")?;
                        if attempt==4 {
                            db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.initiator','owner')
                                WHERE task_id=? AND type='OWNER_TASK_PAUSED'", [&task])?;
                            assert!(!automatic::recover_targeted_decision_tx(db,&task)?);
                            db.execute_batch("ROLLBACK TO changed")?;
                        }
                        event_tx(db,&task,"USER_STEERING",json!({}))?;
                        assert!(!automatic::recover_targeted_decision_tx(db,&task)?);
                        db.execute_batch("ROLLBACK TO changed")?;
                        db.execute("UPDATE runtime_tasks SET review_cycle=5 WHERE task_id=?",[&task])?;
                        assert!(!automatic::recover_targeted_decision_tx(db,&task)?);
                        assert_eq!(domain::task_tx(db,&task)?,before);
                        db.execute_batch("ROLLBACK TO changed")?;
                        assert!(automatic::recover_targeted_decision_tx(db,&task)?,"attempt {attempt}");
                        assert!(!automatic::recover_targeted_decision_tx(db,&task)?);
                        let selected=automatic::owed(db,&task)?.unwrap();
                        assert_eq!(selected.evidence["strategy"],"targeted_repair");
                        assert_eq!(selected.evidence["consultation_guidance"],guidance);
                        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=?
                            AND type='AUTOMATIC_TECHNICAL_CONSULTATION_STARTED' AND json_extract(payload_json,'$.continuation_event')=?",
                            (&task,decision.event),|r|r.get::<_,i64>(0))?,attempt);
                        assert_eq!(automatic::resume_tx(db,&task,selected.event)?.unwrap()["resume"],"execution");
                        db.execute_batch("ROLLBACK TO changed; RELEASE changed")?;
                        db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                            WHERE task_id=? AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'", [&task])?;
                    }
                    db.execute_batch("ROLLBACK TO old_version; RELEASE old_version")?;
                    assert!(automatic::settle_unknown_effects_tx(db,&task)?.is_empty());
                    let old=automatic::unknown_effects(db,&task)?;
                    assert_eq!(old.len(),7);
                    // A previous version discarded this strategy after recording
                    // the very same seven command identities in its settlement.
                    event_tx(db,&task,"AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED",json!({
                        "continuation_event":decision.event,"decision":"unavailable",
                        "reason":"consultation_effects_uncertain","uncertainty":old}))?;
                    db.execute_batch("SAVEPOINT current_command")?;
                    db.execute("INSERT INTO runtime_requests VALUES (?,'same-key','live','outside_command','-',?)",
                        (&task,json!({"settled":true,"complete":false,"outcome_unknown":true}).to_string()))?;
                    support::coordinator_selects_strategy(db,&task,"targeted_repair",guidance)?;
                    let blocked:String=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED' ORDER BY id DESC LIMIT 1",[&task],|r|r.get(0))?;
                    let blocked:Value=serde_json::from_str(&blocked)?;
                    assert_eq!(blocked["reason"],"consultation_effects_uncertain");
                    assert_eq!(blocked["uncertainty"].as_array().unwrap().len(),1);
                    assert_eq!(blocked["uncertainty"][0]["actor"],"live");
                    db.execute_batch("ROLLBACK TO current_command; RELEASE current_command")?;
                    support::coordinator_selects_strategy(db,&task,"targeted_repair",guidance)?;
                    let chosen=automatic::owed(db,&task)?.unwrap();
                    assert_eq!(chosen.evidence["strategy"],"targeted_repair");
                    let resumed=automatic::resume_tx(db,&task,chosen.event)?.unwrap();
                    assert_eq!(resumed["resume"],"execution");
                    assert_eq!(domain::task_tx(db,&task)?,(TaskState::Executing,28));
                    struct Allow;
                    impl scheduler::SchedulingPolicy for Allow {
                        fn may_claim(&self,_:&rusqlite::Transaction<'_>,_:&str,_:&str)->cortex_core::CoreResult<bool>{Ok(true)}
                    }
                    let owner=db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",[&task],
                        |r|Ok(cortex_core::ownership::OwnerEpoch{owner:r.get(0)?,epoch:r.get(1)?}))?;
                    let claimed=scheduler::claim_ready_tx(db,&task,&owner,"native-host",&Allow)?;
                    assert_eq!(claimed.len(),1);
                    assert!(db.query_row("SELECT node_id=? AND status='running' FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                        (&fix,&task,&claimed[0]),|r|r.get::<_,bool>(0))?);
                    assert!(automatic::settle_unknown_effects_tx(db,&task)?.is_empty());
                    assert_eq!(automatic::unknown_effects(db,&task)?,old);
                    assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='RUNTIME_UNCERTAINTY_RECORDED'",[&task],|r|r.get::<_,i64>(0))?,1);
                    return Ok(());
                }
                support::coordinator_selects_strategy(db, &task, "targeted_repair", guidance)?;
                let chosen = automatic::owed(db, &task)?.unwrap();
                automatic::resume_tx(db, &task, chosen.event)?.unwrap();
                assert_eq!(domain::task_tx(db, &task)?, (TaskState::Executing, 28));
                assert!(!automatic::node_escalated(db, &task, &fix, 28)?);
                let (objective, scope): (String, String) = db.query_row(
                    "SELECT objective,scope_json FROM runtime_nodes WHERE task_id=? AND revision=28 AND node_id=?",
                    (&task,&fix), |r| Ok((r.get(0)?,r.get(1)?)))?;
                assert_eq!(serde_json::from_str::<Value>(&scope)?, json!(files));
                for text in [guidance, "r_aaaaaaaaaa03", "Store absolute offsets", "Read absolute offsets",
                    "Show a round trip for all thirteen parts"] {
                    assert!(objective.contains(text), "{objective}");
                }
            }
            complete(&fix, &format!("r_ccccccccccc{cycle}"))?;
        }
        let stored: Value = serde_json::from_str(&db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?", [&task], |r| r.get::<_,String>(0))?)?;
        assert_eq!(stored["verification"], json!(checks));
        assert_eq!(stored["verification_requires_outcomes"], json!(["index"]));
        assert_eq!(stored["carried_outcomes"], json!(carried));
        assert_eq!(stored["outcomes"], json!(outcomes));
        assert_eq!(plan::carry_forward_candidates(db, &task)?, carried);
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id=? AND revision=28
            AND role='worker-explorer' AND status='completed' AND assignment_ref='w-'||node_id
            AND json_extract(result_json,'$.report_ref')=CASE node_id WHEN 'format' THEN 'r_aaaaaaaaaa01'
                WHEN 'samples' THEN 'r_aaaaaaaaaa02' END", [&task], |r| r.get::<_, i64>(0))?, 2);
        Ok(())
    }).unwrap();
    if !historical {
        assert_eq!(observed(&store, &task, "review_cycle")["count"], 13);
    }
    assert_eq!(
        latest(&store, &task, "TARGETED_REVIEW_REPAIR_ASSIGNED")["fixes"],
        json!(["_fix_3_writer"])
    );
    assert_eq!(count(&store, &task, "PLAN_ACCEPTED"), 1);
    assert_eq!(count(&store, &task, "REVIEW_CYCLE_RESET"), 0);
    assert_eq!(count(&store, &task, "VERIFICATION_PASSED"), 0);
}

#[test]
fn verified_owner_stage_gives_only_new_reviewed_work_a_budget() {
    for case in [
        "new",
        "repeat",
        "no_owner_answer",
        "source_drift",
        "replan",
        "same_scope",
        "unowned",
    ] {
        let (_p, store, task) = started();
        let old_fix = "Retain the original edit point";
        let old_file = "docs/audio.md";
        let exhausted = findings(&[(old_file, old_fix)]);
        for revision in 1..=12 {
            let findings = if revision == 1 {
                exhausted.clone()
            } else {
                findings(&[(old_file, &format!("Correct audio check {revision}"))])
            };
            review_round(&store, &task, revision, 1, "a", &findings);
        }
        assert_eq!(
            latest(&store, &task, "AUTOMATIC_CONTINUATION")["reason"],
            "review_cycle_limit"
        );
        store.write(|db| {
            let verified = "b".repeat(64);
            lifecycle::event_tx(db, &task, "PLAN_ACCEPTED",
                json!({"revision":12,"plan":{"tasks":[{"scope":["docs/audio.md"]}]}}))?;
            let approved = lifecycle::event_tx(db, &task, "WORKER_COMPLETED",
                json!({"result":{"verdict":"APPROVE"}}))?;
            lifecycle::event_tx(db, &task, "VERIFICATION_PASSED", json!({
                "revision":12,"review_event":approved,"revision_digest":verified,
                "observed_checkout_digest":verified,"source_evidence":{"kind":"live_checkout"},
            }))?;
            db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,status,answer_text,answer_source,created_at)
                VALUES ('cover',?,'cover','Which result?','answered','Choose a different deliverable','text','now')", [&task])?;
            lifecycle::event_tx(db, &task, "USER_QUESTION_REQUESTED", json!({
                "question_id":"cover","revision":12,"after_verification":true,
                "resume_state":"PLANNING","coordinator":true,
            }))?;
            if case != "no_owner_answer" {
                lifecycle::event_tx(db, &task, "USER_ANSWER_RECEIVED",
                    json!({"question_id":"cover","answer_source":"text"}))?;
                lifecycle::event_tx(db, &task, "COORDINATOR_ANSWER_CLAIMED",
                    json!({"question_id":"cover"}))?;
            }
            if case == "replan" {
                lifecycle::event_tx(db, &task, "REPLAN_REQUEST_ACCEPTED", json!({}))?;
            }
            lifecycle::event_tx(db, &task, "PLAN_ACCEPTED", json!({"revision":13}))?;
            lifecycle::event_tx(db, &task, "EXECUTION_BASELINE", json!({
                "revision":13,"kind":"observed","revision_digest":if case=="source_drift" {"c".repeat(64)} else {verified},
                "incomplete":false,"metadata_only":false,"cap_reached":false,
            }))?;
            Ok(())
        }).unwrap();
        let new = findings(&[(
            if case == "same_scope" {
                old_file
            } else if case == "unowned" {
                "cover/image.jpg"
            } else {
                "docs/cover.jpg"
            },
            "Fix a review finding in the current result",
        )]);
        review_round(
            &store,
            &task,
            13,
            1,
            "c",
            if case == "repeat" { &exhausted } else { &new },
        );
        assert_eq!(fixes(&store, &task, 13), i64::from(case == "new"), "{case}");
        assert_eq!(
            count(&store, &task, "REVIEW_BUDGET_STARTED"),
            i64::from(matches!(case, "new" | "unowned")),
            "{case}"
        );
        if case == "unowned" {
            // New work earns a budget, but a docs writer cannot repair the cover.
            let request = latest(&store, &task, "REVIEW_CHANGES_REQUESTED");
            assert_eq!(request["returned"], true);
            assert_eq!(request["unowned_files"], json!(["cover/image.jpg"]));
        }
        if case == "new" {
            review_round(&store, &task, 14, 1, "d", &exhausted);
            assert_eq!(fixes(&store, &task, 14), 0);
            assert_eq!(count(&store, &task, "REVIEW_BUDGET_STARTED"), 1);
        }
    }
}
