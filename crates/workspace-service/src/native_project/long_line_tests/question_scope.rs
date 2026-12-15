use super::*;
use cortex_core::scheduler::SchedulingPolicy;

#[test]
fn owner_question_yields_only_settled_writes_and_reclaims_before_edit() {
    let (f, store, _, _) = reviewer();
    let owner = TaskMachine::new(&store)
        .create("author", "edit", "owner")
        .unwrap();
    let peer = TaskMachine::new(&store)
        .create("peer", "edit", "owner")
        .unwrap();
    let policy = policy::NativePolicy::default();
    let file = f.0.join("shared.txt");
    fs::write(&file, "first\nsecond\n").unwrap();
    let c = store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='t'",[])?;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id IN ('author','peer')",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES
            ('author',1,'work','worker-backend-dev','Edit','[]','[\"shared.txt\"]','execution','running','a',NULL),
            ('peer',1,'work','worker-backend-dev','Edit','[]','[\"shared.txt\"]','execution','pending',NULL,NULL)",[])?;
        for task in ["author","peer"] {
            cortex_core::access::switch_tx(db,task,"development","fixture","acp_set_mode")?;
        }
        let c=channels::issue_tx(db,"author",&owner,channels::Principal::Worker{assignment:"a"})?;
        channels::bind_session_tx(db,&c,"engine-a")?;
        Ok(c)
    }).unwrap();
    let edit = |credential: &Credential, key: &str, old: &str, new: &str| {
        let i = store
            .read(|db| {
                channels::authenticate(db, &credential.channel_id, credential.secret(), true)
            })
            .unwrap();
        execute_bound(
            &store,
            &i,
            credential,
            "project_edit",
            &json!({"path":"shared.txt","request_key":key,
            "edits":[{"old_string":old,"new_string":new}]}),
            false,
            &f.0,
            true,
            None,
        )
        .unwrap()
    };
    let read_file = || {
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        page(&store, &i, &c, json!({"path":"shared.txt"}))
    };
    read_file();
    let other = store
        .write(|db| {
            lifecycle::event_tx(
                db,
                "author",
                "NATIVE_COMMAND_STARTED",
                json!({"channel_id":c.channel_id,"ref":"command"}),
            )?;
            let request = waits::request_tx_bound(
                db,
                "author",
                &c.channel_id,
                "ask",
                &[waits::QuestionForm {
                    question: "Choose output?".into(),
                    description: None,
                    options: vec![json!("Detailed"), json!("Brief")],
                }],
            )?;
            let wait = waits::current_tx(db, "author", "a")?.unwrap();
            assert!(waits::poll_question_scope_tx(db, &wait)?);
            assert!(!policy.may_claim(db, "peer", "work")?);
            let receipt =
                json!({"tool_call_ref":"command","settled":true,"complete":true,"exit_code":0});
            db.execute(
                "INSERT INTO runtime_requests VALUES ('author','run',?,'command_run','hash',?)",
                (&c.channel_id, receipt.to_string()),
            )?;
            assert!(waits::poll_question_scope_tx(db, &wait)?);
            lifecycle::event_tx(
                db,
                "author",
                "NATIVE_COMMAND_FINISHED",
                json!({"receipt":{"channel_id":c.channel_id,"request_key":"run",
            "tool_call_ref":"command","observation":receipt}}),
            )?;
            assert!(!waits::poll_question_scope_tx(db, &wait)?);
            assert!(policy.may_claim(db, "peer", "work")?);
            db.execute(
                "UPDATE runtime_nodes SET status='running',assignment_ref='b' WHERE task_id='peer'",
                [],
            )?;
            let other = channels::issue_tx(
                db,
                "peer",
                &peer,
                channels::Principal::Worker { assignment: "b" },
            )?;
            channels::bind_session_tx(db, &other, "engine-b")?;
            assert!(waits::answer_tx(
                db,
                "author",
                request["question_id"].as_str().unwrap(),
                "Brief",
                "text",
                None
            )?);
            assert!(waits::claim_tx(db, "author", "a", "engine-a")?.is_none());
            assert!(waits::check_mutation_tx(db, "author", "a").is_err());
            Ok(other)
        })
        .unwrap();
    edit(&other, "peer-edit", "second", "peer");
    assert_eq!(fs::read_to_string(&file).unwrap(), "first\npeer\n");
    store
        .write(|db| {
            channels::revoke_tx(db, &other.channel_id)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE task_id='peer'",
                [],
            )?;
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE task_id='peer'",
                [],
            )?;
            // The real peer edit reserves the file for review after the final
            // execution node completes. The owner answer cannot preempt it.
            assert!(waits::claim_tx(db, "author", "a", "engine-a")?.is_none());
            db.execute(
                "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='peer'",
                [],
            )?;
            let delivery = waits::claim_tx(db, "author", "a", "engine-a")?.unwrap();
            assert_eq!(delivery["answer"], "Brief");
            waits::check_mutation_tx(db, "author", "a")?;
            assert!(!policy.may_claim(db, "peer", "work")?);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        edit(&c, "stale", "first", "author")["structuredContent"]["error"],
        "gateway_stale_read"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "first\npeer\n");
    read_file();
    edit(&c, "rebased", "first", "author");
    assert_eq!(fs::read_to_string(&file).unwrap(), "author\npeer\n");
}

#[test]
fn owner_question_native_writer_retains_scope_through_unconfirmed_shutdown() {
    use cortex_core::{
        ports::ProcessObservation,
        scheduler::{self, retry},
    };
    let (_f, store, _, _) = reviewer();
    let owner = TaskMachine::new(&store)
        .create("author", "edit", "owner")
        .unwrap();
    TaskMachine::new(&store)
        .create("peer", "edit", "owner")
        .unwrap();
    let policy = policy::NativePolicy::default();
    let (c,attempt,reservation,question)=store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='t'",[])?;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='author'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES
            ('author',1,'work','worker-backend-dev','Edit','[]','[\"shared.txt\"]','execution','running','a',NULL),
            ('peer',1,'work','worker-backend-dev','Edit','[]','[\"shared.txt\"]','execution','pending',NULL,NULL)",[])?;
        let c=channels::issue_tx(db,"author",&owner,channels::Principal::Worker{assignment:"a"})?;
        channels::bind_session_tx(db,&c,"engine-a")?;
        let i=channels::authenticate(db,&c.channel_id,c.secret(),true)?;
        let reservation=scheduler::reserve_tx(db,&scheduler::Reservation{
            task:"author",assignment:Some("a"),attempt:&i.attempt,connection:"local",connection_limit:1,
            kind:scheduler::ReservationKind::Worker
        })?.unwrap();
        let request=waits::request_tx_bound(db,"author",&c.channel_id,"ask",&[waits::QuestionForm{
            question:"Choose output?".into(),description:None,options:vec![json!("Detailed"),json!("Brief")]
        }])?;
        let mut wait=waits::current_tx(db,"author","a")?.unwrap();
        assert!(waits::poll_question_scope_tx(db,&wait)?);
        assert!(!waits::retire_question_writer_tx(db,&mut wait,&reservation)?);
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'",[])?;
        assert!(!waits::retire_question_writer_tx(db,&mut wait,"wrong-reservation")?);
        assert!(waits::retire_question_writer_tx(db,&mut wait,&reservation)?);
        assert!(!policy.may_claim(db,"peer","work")?);
        Ok((c,i.attempt,reservation,request["question_id"].as_str().unwrap().to_owned()))
    }).unwrap();
    store
        .write(|db| {
            channels::revoke_tx(db, &c.channel_id)?;
            assert!(scheduler::settle_tx(
                db,
                &reservation,
                ProcessObservation::Unknown
            )?);
            db.execute(
                "UPDATE delegation_provisioning SET status='ambiguous' WHERE task_id='author'",
                [],
            )?;
            assert!(waits::answer_tx(
                db, "author", &question, "Brief", "text", None
            )?);
            assert!(!policy.may_claim(db, "peer", "work")?);
            assert!(waits::claim_tx(db, "author", "a", "engine-a")?.is_none());
            Ok(())
        })
        .unwrap();
    store
        .write(|db| {
            assert!(scheduler::settle_tx(
                db,
                &reservation,
                ProcessObservation::ConfirmedExited
            )?);
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE task_id='author'",
                [],
            )?;
            let cause = "question_writer_retiring";
            retry::record_attempt_ending_tx(
                db,
                "author",
                "a",
                &attempt,
                cause,
                "runtime_restart",
                &json!({"cause":cause}),
            )?;
            assert!(policy.may_claim(db, "peer", "work")?);
            db.execute(
                "UPDATE runtime_nodes SET status='running',assignment_ref='b' WHERE task_id='peer'",
                [],
            )?;
            lifecycle::worker_recovery::retry_stopped_workers_tx(
                db,
                "author",
                retry::RetryWindow::default,
            )?;
            assert_eq!(retry::ordinary_retries_used(db, "author", "work", 1)?, 0);
            let answers = waits::retired_writer_answers(db, "author", 1, "work")?.unwrap();
            assert_eq!(
                answers["sources"][0]["answer"],
                format!("{question}:answer")
            );
            assert!(!policy.may_claim(db, "author", "work")?);
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE task_id='peer'",
                [],
            )?;
            assert!(policy.may_claim(db, "author", "work")?);
            assert_eq!(
                db.query_row(
                    "SELECT answer_text FROM pending_questions WHERE id=? AND status='answered'",
                    [&question],
                    |r| r.get::<_, String>(0)
                )?,
                "Brief"
            );
            Ok(())
        })
        .unwrap();
}
