//! A delivery cursor follows confirmed coordinator history, not task-wide activity.
mod support;
use cortex_core::{
    channels::{self, Credential, Principal},
    coordinator_delta::{self, confirm_tx, prepare_tx},
    lifecycle::{event_tx, TaskMachine},
    ownership::OwnerEpoch,
    recovery_context, CoreResult,
};
use rusqlite::Transaction;
use serde_json::json;
use support::Project;

fn session(
    db: &Transaction<'_>,
    owner: &OwnerEpoch,
    source: Option<(i64, &str)>,
) -> CoreResult<(Credential, i64)> {
    session_for(db, owner, source, Principal::Coordinator)
}

fn session_for(
    db: &Transaction<'_>,
    owner: &OwnerEpoch,
    source: Option<(i64, &str)>,
    principal: Principal<'_>,
) -> CoreResult<(Credential, i64)> {
    let results = matches!(principal, Principal::WorkerResults { .. });
    let c = channels::issue_tx(db, "t", owner, principal)?;
    let i = channels::authenticate(db, &c.channel_id, c.secret(), false)?;
    if results {
        assert_eq!(i.stage.as_deref(), Some("active_steering"));
    }
    if let Some((id, old)) = source {
        event_tx(
            db,
            "t",
            "COORDINATOR_SESSION_RESUME_CLAIMED",
            json!({
                "source":id,"channel_id":c.channel_id,"from_channel_id":old,"engine":"codex-acp","session":"history"
            }),
        )?;
    }
    channels::bind_session_tx(db, &c, "history")?;
    let id = event_tx(
        db,
        "t",
        "NATIVE_SESSION_CONFIGURED",
        json!({
            "channel_id":c.channel_id,"engine":"codex-acp","ordinary_coordinator":!results,
            "main_coordinator_worker_results":results,
            "session":"history","engine_session_ref":format!("native:{}:history",i.attempt)
        }),
    )?;
    event_tx(
        db,
        "t",
        "COORDINATOR_SESSION_PATH",
        json!({
            "channel_id":c.channel_id,"session":"history","path":if source.is_some(){"resumed"}else{"fresh"}
        }),
    )?;
    recovery_context::generation_tx(
        db,
        &c,
        if source.is_some() {
            "session_replacement"
        } else {
            "session_open"
        },
        None,
    )?;
    Ok((c, id))
}

fn retire(db: &Transaction<'_>, c: &Credential) -> CoreResult<()> {
    channels::revoke_tx(db, &c.channel_id)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&c.channel_id],
    )?;
    Ok(())
}

fn turn(
    db: &Transaction<'_>,
    c: &Credential,
    through: i64,
    id: &str,
    prompt: &str,
    reason: &str,
) -> CoreResult<i64> {
    recovery_context::record_delivery_tx(
        db,
        c,
        id,
        "instructions",
        prompt,
        "brief",
        "catalogue",
        &[],
    )?;
    db.execute(
        "UPDATE capsule_deliveries SET state='delivery_confirmed' WHERE id=?",
        [id],
    )?;
    let reply = event_tx(
        db,
        "t",
        "NATIVE_TURN_SETTLED",
        json!({"channel_id":c.channel_id,"stop_reason":reason}),
    )?;
    confirm_tx(db, "t", &c.channel_id, "history", through, reply)?;
    Ok(reply)
}

#[test]
fn only_confirmed_input_follows_the_exact_loaded_history() {
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "old goal", "owner")
        .unwrap();
    store.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='PLANNING'",[])?;
        let (first,config)=session(db,&owner,None)?;
        let watermark=coordinator_delta::cursor_tx(db,"t")?;
        assert!(prepare_tx(db,"t",&first.channel_id,"history")?.is_none());
        let (id,full)=recovery_context::delivery_tx(db,&first)?;
        event_tx(db,"t","WORKER_COMPLETED",json!({"assignment_ref":"worker","result":{"report_ref":"report-1"}}))?;
        let reply=turn(db,&first,watermark,&id,&full,"end_turn")?;
        retire(db,&first)?;
        let (second,_)=session(db,&owner,Some((config,&first.channel_id)))?;
        let read=||prepare_tx(db,"t",&second.channel_id,"history");
        assert!(prepare_tx(db,"t",&second.channel_id,"other")?.is_none());
        event_tx(db,"t","NATIVE_COMMAND_FINISHED",json!({"receipt":{"argv":["never replay"],"tool_call_ref":"command-1","observation":{"exit_code":7,"complete":true,"output":"private output"}}}))?;
        event_tx(db,"t","USER_STEERING",json!({"text":"owner update","request":"input-1"}))?;
        db.execute(
            "INSERT INTO pending_questions (id,task_id,dedup_key,text,status,answer_text,created_at,answered_at,answer_source)
             VALUES ('question','t','q','Which file?','answered','owner answer','now','now','owner')",[])?;
        event_tx(db,"t","NATIVE_QUESTION_ANSWERED",json!({"question_id":"question"}))?;
        let delta=read()?.unwrap();
        assert_eq!(delta.settled_event,reply);
        assert!(delta.prompt.starts_with("Continue"));
        assert!(delta.prompt.contains("report-1") && delta.prompt.contains("command-1"));
        assert!(delta.prompt.contains("owner update"));
        assert!(delta.prompt.contains("owner answer"));
        assert!(!delta.prompt.contains("never replay") && !delta.prompt.contains("private output") && !delta.prompt.contains("old goal"));
        let id=recovery_context::delta_delivery_tx(db,&second,&delta.prompt)?;
        turn(db,&second,delta.through,&id,&delta.prompt,"cancelled")?;
        let next=read()?.unwrap();
        assert_eq!(next.prompt,delta.prompt);
        let id=recovery_context::delta_delivery_tx(db,&second,&next.prompt)?;
        event_tx(db,"t","PLAN_AMENDED",json!({"revision":2,"plan":{"tasks":[]}}))?;
        turn(db,&second,next.through,&id,&next.prompt,"end_turn")?;
        let pending=read()?.unwrap();
        assert!(pending.prompt.contains("PLAN_AMENDED"));
        assert!(!pending.prompt.contains("owner update"));
        let id=recovery_context::delta_delivery_tx(db,&second,&pending.prompt)?;
        turn(db,&second,pending.through,&id,&pending.prompt,"end_turn")?;
        assert_eq!(read()?.unwrap().prompt,"Continue");
        recovery_context::generation_tx(db,&second,"observed_compaction",Some("compact-1"))?;
        assert!(read()?.is_none());
        let (_,baseline)=recovery_context::coordinator_full_tx(db,&second)?;
        assert_eq!(recovery_context::capsule_kind(&baseline),"full");
        retire(db,&second)?;
        // An adapter returning the same opaque id for a fresh session does not
        // prove it loaded any of the earlier conversation.
        let (fresh,_)=session(db,&owner,None)?;
        assert!(prepare_tx(db,"t",&fresh.channel_id,"history")?.is_none());
        Ok(())
    }).unwrap();
}

#[test]
fn continue_reminds_only_about_the_current_undecided_phase() {
    for advance in ["review", "verification"] {
        let project = Project::new();
        let store = project.open();
        let owner = TaskMachine::new(&store)
            .create("t", "goal", "owner")
            .unwrap();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING',revision=1,review_cycle=0",
                    [],
                )?;
                let (c, _) = session(db, &owner, None)?;
                let through = coordinator_delta::cursor_tx(db, "t")?;
                let (id, full) = recovery_context::delivery_tx(db, &c)?;
                turn(db, &c, through, &id, &full, "end_turn")?;
                let read = || prepare_tx(db, "t", &c.channel_id, "history");
                assert_eq!(read()?.unwrap().prompt, "Continue");
                event_tx(
                    db,
                    "t",
                    "WORKER_COMPLETED",
                    json!({"assignment_ref":"worker","result":{"report_ref":"report-1"}}),
                )?;
                let ready = event_tx(
                    db,
                    "t",
                    "COORDINATOR_PHASE_READY",
                    json!({"revision":1,"review_cycle":0,"advance":advance}),
                )?;
                let phase = recovery_context::snapshot(db, "t")?["pending_phase"].clone();
                assert_eq!(phase["readiness_event"], ready);
                assert_eq!(phase["advance"], advance);
                let first = read()?.unwrap();
                assert!(first.prompt.contains(&phase.to_string()));
                assert!(first.prompt.contains("report-1"));
                let id = recovery_context::delta_delivery_tx(db, &c, &first.prompt)?;
                turn(db, &c, first.through, &id, &first.prompt, "cancelled")?;
                let retry = read()?.unwrap();
                assert_eq!(first.prompt, retry.prompt);
                let id = recovery_context::delta_delivery_tx(db, &c, &retry.prompt)?;
                turn(db, &c, retry.through, &id, &retry.prompt, "end_turn")?;
                for _ in 0..2 {
                    let reminder = read()?.unwrap();
                    assert!(reminder.prompt.starts_with("Continue"));
                    assert!(!reminder.prompt.contains("report-1"));
                    let record = json!({"context_changes":{"pending_phase":phase}}).to_string();
                    assert_eq!(reminder.prompt.lines().last(), Some(record.as_str()));
                    let id = recovery_context::delta_delivery_tx(db, &c, &reminder.prompt)?;
                    turn(db, &c, reminder.through, &id, &reminder.prompt, "end_turn")?;
                }
                if advance == "review" {
                    event_tx(db, "t", "COORDINATOR_PHASE_AUTHORIZED", phase)?;
                } else {
                    db.execute("UPDATE runtime_tasks SET revision=2", [])?;
                }
                let cleared = read()?.unwrap();
                assert!(cleared.prompt.contains("\"pending_phase\":null"));
                let id = recovery_context::delta_delivery_tx(db, &c, &cleared.prompt)?;
                turn(db, &c, cleared.through, &id, &cleared.prompt, "end_turn")?;
                assert_eq!(read()?.unwrap().prompt, "Continue");
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn a_report_page_leaves_later_events_for_the_next_turn() {
    use cortex_core::lifecycle::worker_results::{pending, SETTLED_EVENT};
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    store.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='PLANNING'",[])?;
        let (first,config)=session(db,&owner,None)?;
        let through=coordinator_delta::cursor_tx(db,"t")?;
        let (id,full)=recovery_context::delivery_tx(db,&first)?;
        turn(db,&first,through,&id,&full,"end_turn")?;
        retire(db,&first)?;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES
            ('t',1,'one','worker-backend-dev','work','[]','[]','execution','completed','a1','{}'),
            ('t',1,'two','worker-backend-dev','work','[]','[]','execution','running','a2',NULL)",[])?;
        event_tx(db,"t","WORKER_FAILED",json!({"assignment_ref":"other","reason":"unrelated-failure"}))?;
        let batch=event_tx(db,"t","WORKER_COMPLETED",json!({"assignment_ref":"a1","result":{"report_ref":"report-1"}}))?;
        let admitted=pending(db,"t",1)?.expect("first completed report");
        assert_eq!((admitted.after,admitted.through),(0,batch));
        let (page,second)=session_for(db,&owner,Some((config,&first.channel_id)),Principal::WorkerResults {
            revision:1,after:admitted.after,through:admitted.through
        })?;
        // The second report and owner input arrive after the host admitted the page.
        db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE assignment_ref='a2'",[])?;
        event_tx(db,"t","WORKER_COMPLETED",json!({"assignment_ref":"a2","result":{"report_ref":"report-2"}}))?;
        event_tx(db,"t","USER_STEERING",json!({"text":"later input"}))?;
        let delta=prepare_tx(db,"t",&page.channel_id,"history")?.unwrap();
        let brief = json!({"reports":admitted.reports}).to_string();
        assert_eq!(brief.matches("report-1").count(),1);
        assert!(!delta.prompt.contains("report-1"));
        assert!(delta.prompt.contains("unrelated-failure"));
        assert!(!delta.prompt.contains("report-2") && !delta.prompt.contains("later input"));
        let id=recovery_context::delta_delivery_tx(db,&page,&delta.prompt)?;
        let reply=turn(db,&page,delta.through,&id,&delta.prompt,"end_turn")?;
        assert_eq!(prepare_tx(db,"t",&page.channel_id,"history")?.unwrap().prompt,delta.prompt);
        event_tx(db,"t",SETTLED_EVENT,json!({"channel_id":page.channel_id,"through":batch,"revision":1,"after":0,"settled_event":reply}))?;
        confirm_tx(db,"t",&page.channel_id,"history",delta.through,reply)?;
        retire(db,&page)?;
        db.execute("UPDATE runtime_tasks SET state='PLANNING'",[])?;
        let (next,_)=session(db,&owner,Some((second,&page.channel_id)))?;
        let ordinary=prepare_tx(db,"t",&next.channel_id,"history")?.unwrap();
        assert!(ordinary.prompt.contains("report-2") && ordinary.prompt.contains("later input"));
        assert!(!ordinary.prompt.contains("report-1"));
        let id=recovery_context::delta_delivery_tx(db,&next,&ordinary.prompt)?;
        recovery_context::record_delivery_tx(db,&next,&id,"instructions",&ordinary.prompt,"brief","catalogue",&[])?;
        // The same revision resumes execution. A report arriving while the
        // coordinator is answering Continue must still be delivered.
        db.execute("UPDATE runtime_tasks SET state='EXECUTING'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES
            ('t',1,'three','worker-backend-dev','work','[]','[]','execution','completed','a3','{}'),
            ('t',1,'four','worker-backend-dev','work','[]','[]','execution','running','a4',NULL)",[])?;
        let during=event_tx(db,"t","WORKER_COMPLETED",json!({"assignment_ref":"a3","result":{"report_ref":"report-3"}}))?;
        assert_eq!(pending(db,"t",1)?.unwrap().reports.len(),2);
        db.execute("UPDATE capsule_deliveries SET state='delivery_confirmed' WHERE id=?",[&id])?;
        let reply=event_tx(db,"t","NATIVE_TURN_SETTLED",json!({"channel_id":next.channel_id,"stop_reason":"end_turn"}))?;
        confirm_tx(db,"t",&next.channel_id,"history",ordinary.through,reply)?;
        retire(db,&next)?;
        let remaining=pending(db,"t",1)?.unwrap();
        assert_eq!(remaining.reports.len(),1);
        assert_eq!(remaining.reports[0]["event"],during);
        assert_eq!(remaining.reports[0]["report_ref"],"report-3");
        Ok(())
    }).unwrap();
}
