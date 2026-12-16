//! An interruption requires a scoped coordinator decision before another reviewer is claimed.
mod support;
use cortex_core::{
    channels::{self, Principal},
    lifecycle::{
        automatic::{self, ConsultationAdmission, ConsultationDecision},
        completion::{self, EvidenceSnapshot},
        domain, event_tx, execution, TaskMachine,
    },
    scheduler::{
        policy::NativePolicy,
        retry::{self, RetryWindow},
    },
    session_resume::{self, Kind},
    TaskState,
};
use serde_json::json;
use support::Project;

#[test]
fn scoped_decision_resumes_only_the_same_unfinished_review_once() {
    for case in [
        "resume",
        "restart",
        "changed_checkout",
        "replan",
        "changed_owner_input",
        "unsettled",
    ] {
        let project = Project::new();
        let store = project.open();
        let owner = TaskMachine::new(&store)
            .create("t", "goal", "owner")
            .unwrap();
        store.write(|db| {
            let mut snapshot = EvidenceSnapshot { project_digest:Some("a".repeat(64)), ..Default::default() };
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,review_cycle=1,plan_json='{}'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'producer','worker-backend-dev','work','[]','[]','execution','completed','pa','{}')", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','review','[\"producer\"]','[]','review','running','ar',NULL)", [])?;
            db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
                VALUES ('ar','t','xr','worker-code-reviewer','ready','terminated','cr','es',1,'now','now')", [])?;
            db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
                VALUES ('cr','fixture','t','thread','worker','ar','xr',1,'now')", [])?;
            db.execute("INSERT INTO capacity_reservations VALUES ('r','fixture','t','ar','xr','worker','released','now','now','process_exited')", [])?;
            event_tx(db, "t", "ASSIGNMENT_CREATED",json!({"node":"_review_1","revision":1,"assignment_ref":"ar"}))?;
            let packet = |assignment:&str, file:&str| event_tx(db,"t","REVIEW_PACKET",json!({
                "assignment_ref":assignment,"node":"_review_1","binding":{"kind":"checkout"},
                "packet":{"changed_files":{"files":[{"path":file}],"complete":true}}
            }));
            packet("ar","a.rs")?;
            completion::start_review_tx(db, "t", "ar", &snapshot)?;
            event_tx(db,"t","NATIVE_ACCESS_MODE_CONFIRMED",json!({"channel_id":"cr","session":"es","access":"guarded","mode":"read-only"}))?;
            event_tx(db,"t",session_resume::CONFIGURED,json!({
                "channel_id":"cr","assignment":"ar","session":"es","engine_session_ref":"native:xr:es",
                "engine":"codex-acp","model":"model","parameters":{},"profile":"worker-code-reviewer",
                "read_only":false,"cwd":"/work","worktree":null,"instructions_sha256":"same"
            }))?;
            let (cause, class, ending) = if case == "restart" {
                ("service_restarted", "runtime_restart", json!({"cause":"service_restarted","boot_id":"new-boot"}))
            } else {
                ("native_task_interrupted","owner_paused",json!({"origin":"owner","owner_paused":true}))
            };
            retry::record_attempt_ending_tx(db,"t","ar","xr",cause,class,&ending)?;
            execution::advance_tx(&store,db,"t",&owner,&NativePolicy::default(),RetryWindow::default,execution::Observation{
                state:TaskState::Reviewing,revision:1,checkout_wait:false,checkout_busy:false,defer_read_only:false,
                write_baseline:false,observe_execution:false,failed_through:0,e:&snapshot,baseline_manifest:None})?;
            let stop = automatic::owed(db,"t")?.expect("coordinator decision");
            assert_eq!(stop.evidence["reason"],class);
            assert_eq!(stop.evidence["available_recovery_strategies"],json!(["resume_review","repair"]));
            assert!(automatic::resume_tx(db,"t",stop.event)?.is_none());
            let ConsultationAdmission::Run(admission) = automatic::admit_consultation_tx(db,"t",stop.event)? else { panic!("no admission") };
            let request = format!("stop:{}:{admission}",stop.event);
            let channel = channels::issue_tx(db,"t",&owner,Principal::TechnicalRecovery { request:&request,action:"retry" })?;
            channels::bind_session_tx(db,&channel,"coordinator-session")?;
            let identity = channels::authenticate(db,&channel.channel_id,channel.secret(),true)?;
            let strategy = if case == "replan" { "repair" } else { automatic::RESUME_REVIEW };
            channels::record_technical_recovery_tx(db,&identity,&channel.channel_id,&json!({
                "decision":"retry","strategy":strategy,"reason":"The owner resumed the task. Finish reviewing the existing producer result."}))?;
            channels::revoke_tx(db,&channel.channel_id)?;
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [&channel.channel_id])?;
            automatic::finish_consultation_tx(db,"t",stop.event,ConsultationDecision::Retry)?;
            let decision = automatic::owed(db,"t")?.unwrap();
            match case {
                "changed_checkout" => snapshot.project_digest=Some("b".repeat(64)),
                "changed_owner_input" => {event_tx(db,"t","USER_ANSWER_RECEIVED",json!({"text":"Change the goal"}))?;}
                "unsettled" => {
                    db.execute("INSERT INTO runtime_requests VALUES ('t','uncertain','cr','outside_command','key',?)",
                        [json!({"pending":true,"tool_call_ref":"cmd1"}).to_string()])?;
                }
                _ => {}
            }
            let result = automatic::resume_with_review_snapshot_tx(db,"t",decision.event,Some(&snapshot));
            if case == "unsettled" {
                assert_eq!(result.unwrap_err().code(),"native_command_outcome_pending");
                assert_eq!(domain::task_tx(db,"t")?.0,TaskState::Recovering);
            } else {
                assert!(result?.is_some());
                let state = if matches!(case, "resume" | "restart") { TaskState::Reviewing } else { TaskState::Planning };
                assert_eq!(domain::task_tx(db,"t")?,(state,1));
                assert!(automatic::resume_with_review_snapshot_tx(db,"t",decision.event,Some(&snapshot))?.is_none());
            }
            let (pending, retries, completed): (bool,i64,bool) = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE stage='review' AND status='pending' AND assignment_ref IS NULL AND result_json IS NULL),
                 (SELECT count(*) FROM runtime_events WHERE type='ASSIGNMENT_RETRIED'),
                 EXISTS(SELECT 1 FROM runtime_nodes WHERE node_id='producer' AND status='completed' AND assignment_ref='pa' AND result_json='{}')",
                 [],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            assert_eq!(pending,matches!(case, "resume" | "restart"));
            assert_eq!(retries, i64::from(matches!(case, "resume" | "restart")));
            assert!(completed);
            if matches!(case, "resume" | "restart") {
                let claim = || cortex_core::scheduler::claim_ready_tx(db,"t",&owner,"native-host",&NativePolicy::default());
                let replacements = claim()?;
                assert_eq!(replacements.len(),1);
                assert_ne!(replacements[0],"ar");
                assert!(claim()?.is_empty());
                assert!(automatic::admit_review_packet_tx(db,"t",1,"_review_1",&snapshot)?);
                let new = replacements[0].as_str();
                assert!(session_resume::find_tx(db,"t",new)?.candidate.is_none());
                db.execute_batch("SAVEPOINT review_session")?;
                packet(new,"b.rs")?;
                completion::start_review_tx(db,"t",new,&snapshot)?;
                assert!(session_resume::find_tx(db,"t",new)?.candidate.is_none());
                db.execute_batch("ROLLBACK TO review_session")?;
                packet(new,"a.rs")?;
                completion::start_review_tx(db,"t",new,&snapshot)?;
                let reviewer = channels::issue_tx(db,"t",&owner,Principal::Worker{assignment:new})?;
                let worker = channels::authenticate(db,&reviewer.channel_id,reviewer.secret(),false)?;
                cortex_core::scheduler::reserve_tx(db,&cortex_core::scheduler::Reservation{
                    task:"t",connection:"fixture",assignment:Some(new),attempt:&worker.attempt,
                    kind:cortex_core::scheduler::ReservationKind::Worker,connection_limit:2
                })?.unwrap();
                let candidate = session_resume::find_tx(db,"t",new)?.candidate.expect("same reviewer");
                assert_eq!(candidate.kind, Kind::InterruptedReview);
                assert_eq!(candidate.session,"es");
                db.execute_batch("SAVEPOINT access_change")?;
                event_tx(db,"t","NATIVE_ACCESS_SWITCHED",json!({"mode":"auto"}))?;
                assert!(!session_resume::claim_tx(db,"t",new,&candidate)?);
                db.execute_batch("ROLLBACK TO access_change; RELEASE access_change")?;
                assert!(session_resume::claim_tx(db,"t",new,&candidate)?);
                assert!(!session_resume::claim_tx(db,"t",new,&candidate)?);
                db.execute_batch("ROLLBACK TO review_session; RELEASE review_session")?;
                snapshot.project_digest=Some("c".repeat(64));
                assert!(!automatic::admit_review_packet_tx(db,"t",1,"_review_1",&snapshot)?);
                assert_eq!(domain::task_tx(db,"t")?,(TaskState::Recovering,1));
            }
            Ok(())
        }).unwrap();
    }
}
