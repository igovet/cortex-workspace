//! Exercise the repair graph and the same authenticated document calls used by workers.
use super::*;
use cortex_core::{deliverables, lifecycle::review, ownership::OwnerEpoch, workspace};
use std::path::PathBuf;

struct Project(PathBuf);
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn task_owner(db: &rusqlite::Connection, task: &str) -> CoreResult<OwnerEpoch> {
    Ok(db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )?)
}

// These fixtures bind in-process sessions. Close each one when its last call returns.
fn close_session(db: &rusqlite::Transaction<'_>, channel: &Credential) -> CoreResult<()> {
    channels::revoke_tx(db, &channel.channel_id)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&channel.channel_id],
    )?;
    Ok(())
}

struct Worker {
    channel: Credential,
    identity: Identity,
}

impl Worker {
    fn start(store: &Store, task: &str, node: &str) -> CoreResult<Self> {
        store.write(|db| {
            let assignment = if review::evidence_continuation(db, task, 1, node)?.is_some() {
                format!("{node}-continuation-{}", crate::identity()?)
            } else {
                node.to_owned()
            };
            let updated = db.execute(
                "UPDATE runtime_nodes SET status='running',assignment_ref=?
                 WHERE task_id=? AND revision=1 AND node_id=? AND status='pending'",
                (&assignment, task, node),
            )?;
            assert_eq!(updated, 1);
            let owner = task_owner(db, task)?;
            let channel = channels::issue_tx(
                db,
                task,
                &owner,
                channels::Principal::Worker {
                    assignment: &assignment,
                },
            )?;
            channels::bind_session_tx(db, &channel, &assignment)?;
            let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
            Ok(Self { channel, identity })
        })
    }

    fn call(&self, store: &Store, tool: &str, args: Value) -> CoreResult<Value> {
        execute(store, &self.channel, &self.identity, tool, &args)
    }

    fn draft(&self, store: &Store, text: &str) -> CoreResult<(Value, String)> {
        let template = cortex_core::assignment_brief::template_for(
            self.identity.profile.as_deref().unwrap(),
            "execution",
        );
        let draft = self.call(
            store,
            "create_draft",
            json!({"template":template,"request_key":"draft"}),
        )?;
        let mut body = format!(
            "{}\n\n# Evidence map\n\n{text}",
            draft["required_first_line"].as_str().unwrap()
        );
        for section in cortex_core::assignment_brief::sections(template, "execution")
            .iter()
            .filter(|s| s.required)
        {
            body.push_str(&format!("\n\n## {}\n{text}", section.heading));
        }
        self.call(
            store,
            "draft_write",
            json!({"draft_id":draft["draft_id"],"content":body,"request_key":"write"}),
        )?;
        Ok((draft["draft_id"].clone(), body))
    }

    fn publish(&self, store: &Store, id: &Value, artifacts: &Value) -> CoreResult<Value> {
        self.call(
            store,
            "write_report",
            json!({
                "draft_id":id,"artifacts":artifacts,"title":"Evidence map",
                "summary":"Doc revision","author":"Worker","request_key":"publish"
            }),
        )
    }

    fn finish(&self, store: &Store, report: &Value) -> CoreResult<()> {
        crate::native_results::submit(
            store,
            &self.channel,
            &self.identity,
            &json!({"report":report["report_id"],"summary":"Recorded results","request_key":"result","checks":[]}),
            lifecycle::completion::EvidenceSnapshot::default(),
            &[],
        )?;
        store.write(|db| close_session(db, &self.channel))
    }
}

fn brief(store: &Store, task: &str, node: &str) -> CoreResult<Value> {
    store.read(|db| {
        let (role, objective, scope): (String, String, String) = db.query_row(
            "SELECT role,objective,scope_json FROM runtime_nodes
             WHERE task_id=? AND revision=1 AND node_id=?",
            (task, node),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        crate::native_driver::assignment_brief(
            db,
            task,
            node,
            node,
            &role,
            &objective,
            &scope,
            "execution",
        )
    })
}

fn request_changes(store: &Store, task: &str, cycle: usize, findings: Value) -> CoreResult<()> {
    review_result(store, task, cycle, findings, "REQUEST_CHANGES")
}

fn review_result(
    store: &Store,
    task: &str,
    cycle: usize,
    findings: Value,
    verdict: &str,
) -> CoreResult<()> {
    // The test supplies the independent reviewer's observations. Publish its report so every
    // dependency in the subsequent worker brief resolves to actual immutable report bytes.
    let reviewer = format!("_review_{cycle}");
    let publisher = Publisher::new(store);
    let draft = publisher.create_draft(task, &reviewer, "general", "review-draft")?;
    let markdown = format!(
        "{}\n\n# Review\n\n{}",
        draft.markdown.lines().next().unwrap(),
        findings
    );
    publisher.write_draft(task, &reviewer, &draft.draft_id, &markdown)?;
    let report = publisher.publish(
        task,
        &reviewer,
        &draft.draft_id,
        "review-publication",
        Publication {
            title: "Review of the map",
            summary: "Changes requested",
            author: "Reviewer",
            source_revision: 0,
            artifacts: json!([]),
        },
    )?;
    let sources: Vec<_> = findings
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| &finding["node"])
        .collect();
    let result = json!({
        "verdict":verdict, "review_independence":{"status":"independent"}, "report_ref":report.report_id, "report_digest":report.sha256,
        "summary":"Correct the observations", "findings":findings
    });
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',review_cycle=? WHERE task_id=?", (cycle as i64,task))?;
        db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,scope_json,dependencies_json,stage,status,assignment_ref,result_json)
                    VALUES (?,1,?,'worker-code-reviewer','Review','[]',?,'review','completed',?,?)",
            (task,&reviewer,json!(sources).to_string(),&reviewer,result.to_string()))?;
        lifecycle::event_tx(db, task, "REVIEW_PACKET", json!({
            "assignment_ref":reviewer,"packet":{"finding_references":sources,"review_strategy":{"risk":"standard"}}
        }))?;
        let errors = review::finding_scope_errors(db, task, &reviewer, findings.as_array().unwrap(), true)?;
        assert!(errors.references.is_empty() && errors.files.is_empty(), "{:?} {:?}", errors.references, errors.files);
        review::advance_tx(db, task)?;
        authorize_repair(db, task, &reviewer, &report.report_id)
    })
}

fn authorize_repair(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    reviewer: &str,
    report: &str,
) -> CoreResult<()> {
    use lifecycle::automatic::{self, ConsultationAdmission, ConsultationDecision};
    let owed = automatic::owed(db, task)?.expect("pending review decision");
    assert_eq!(
        owed.evidence["reason"],
        "review_findings_require_coordinator"
    );
    let packet = &owed.evidence["review_recovery"];
    assert_eq!(packet["review"], reviewer);
    assert_eq!(packet["report_ref"], report);
    assert!(automatic::resume_tx(db, task, owed.event)?.is_none());
    let ConsultationAdmission::Run(admission) =
        automatic::admit_consultation_tx(db, task, owed.event)?
    else {
        panic!("missing review consultation")
    };
    let request = format!("stop:{}:{admission}", owed.event);
    let channel = channels::issue_tx(
        db,
        task,
        &task_owner(db, task)?,
        channels::Principal::TechnicalRecovery {
            request: &request,
            action: "retry",
        },
    )?;
    channels::bind_session_tx(db, &channel, &request)?;
    let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
    channels::record_technical_recovery_tx(
        db,
        &identity,
        &channel.channel_id,
        &json!({"decision":"retry","strategy":"targeted_repair",
            "reason":format!("Follow the findings from {report}. Keep independent outputs and check the corrected document against the cited observations.")}),
    )?;
    close_session(db, &channel)?;
    automatic::finish_consultation_tx(db, task, owed.event, ConsultationDecision::Retry)?;
    let chosen = automatic::owed(db, task)?.expect("accepted review decision");
    assert_eq!(chosen.evidence["strategy"], "targeted_repair");
    let resumed = automatic::resume_tx(db, task, chosen.event)?.expect("authorized repair");
    assert_eq!(resumed["resume"], "execution");
    Ok(())
}

fn finish_evidence(store: &Store, task: &str) -> CoreResult<()> {
    let sibling = Worker::start(store, task, "evidence")?;
    let (draft, _) = sibling.draft(store, "Independent observation.")?;
    let observations = sibling.publish(store, &draft, &json!([]))?;
    sibling.finish(store, &observations)
}

fn fixture(owner: &str, outputs: Value) -> CoreResult<(Project, Store, String)> {
    let path =
        Project(std::env::temp_dir().join(format!("typed-repair-{}", crate::identity().unwrap())));
    std::fs::create_dir(&path.0)?;
    let store = Store::open(
        cortex_core::ProjectKey::new(&path.0, cortex_core::StoreChannel::Dev)?,
        cortex_core::OpenMode::Initialize,
    )?;
    store.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [path.0.to_str()],
        )?;
        Ok(())
    })?;
    let command = |op: &str, key: &str, target: Value, version: Value, payload: Value| {
        json!({
            "protocol":{"major":1,"minor":8},"requestId":key,"projectId":"p","actorId":"owner",
            "operation":op,"target":target,"expectedVersion":version,"ownerEpoch":null,"payload":payload
        })
    };
    let draft = workspace::create_draft(
        &store,
        "p",
        "owner",
        &command(
            "tasks.create",
            "create",
            json!("p"),
            json!("0"),
            json!({"description":"Audit the release","checkout":{"kind":"main"}}),
        ),
    )?
    .receipt;
    let card = draft["target"].as_str().unwrap();
    let started = workspace::start_native(
        &store,
        "p",
        "owner",
        &command(
            "tasks.start",
            "start",
            json!(card),
            draft["entityVersion"].clone(),
            json!({}),
        ),
    )?;
    let task = started["task"].as_str().unwrap().to_owned();
    store.write(|db|{
        db.execute("INSERT INTO workspace_task_options VALUES (?,?) ON CONFLICT(task_id) DO UPDATE SET options_json=excluded.options_json",(card,json!({"sprintDeliverables":{"sprintId":"s","produces":outputs}}).to_string()))?;
        let mut plan=json!({"outcomes":[{"id":"publication","statement":"Publish the requested sprint outputs for downstream consumers."}],"tasks":[
            {"id":owner,"role":"worker-general","dependencies":[],"scope":["docs"],
             "work_kind":"writing","competencies":["documentation"],"typed_outputs":outputs,"delivers":["publication"]},
            {"id":"evidence","role":"worker-general","dependencies":[],"scope":["observations"]}
        ],"verification":[]});
        deliverables::bind_plan_outputs(db,&task,&mut plan)?;
        db.execute("UPDATE runtime_tasks SET revision=1,state='EXECUTING',plan_json=? WHERE task_id=?",(plan.to_string(),&task))?;
        for node in plan["tasks"].as_array().unwrap(){
            db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status) VALUES (?,1,?,?,'Collect evidence','[]',?,'execution','pending')",(&task,node["id"].as_str(),node["role"].as_str(),node["scope"].to_string()))?;
        }
        Ok(())
    })?;
    Ok((path, store, task))
}

#[test]
fn selected_typed_repair_hands_off_exact_markdown_across_two_rounds() -> CoreResult<()> {
    let map = json!({"name":"map","version":"2.1","kind":"markdown"});
    let index = json!({"name":"index","version":"1","kind":"json"});
    let mut index_data = index.clone();
    index_data["data"] = json!({"entries":3});
    let owner = "close_evidence_gaps_and_publish";
    let (_path, store, task_id) = fixture(owner, json!([map, index]))?;
    let task = task_id.as_str();
    assert_eq!(
        brief(&store, task, owner)?["sprint_deliverables"]["produces"],
        json!([map, index])
    );
    let producer = Worker::start(&store, task, owner)?;
    let sibling = Worker::start(&store, task, "evidence")?;
    let (draft, mut text) =
        producer.draft(&store, "Original map: the library has two entrances.")?;
    assert_eq!(
        sibling
            .call(&store, "read_draft", json!({"draft_id":draft}))
            .unwrap_err()
            .code(),
        "draft_not_owned"
    );
    let (evidence_draft, _) = sibling.draft(&store, "The west entrance was closed.")?;
    assert_eq!(
        sibling
            .publish(&store, &evidence_draft, &json!([map]))
            .unwrap_err()
            .code(),
        "deliverable_output_wrong_node"
    );
    let observations = sibling.publish(&store, &evidence_draft, &json!([]))?;
    sibling.finish(&store, &observations)?;
    let mut previous = producer.publish(&store, &draft, &json!([map, index_data]))?;
    producer.finish(&store, &previous)?;
    let mut source = owner.to_owned();
    for (cycle, correction) in [
        (1, "Mark the west entrance closed."),
        (2, "Record the east entrance reopening date."),
    ] {
        let mut findings = vec![
            json!({"node":source,"files":["docs/map.md"],"fix":correction,"cross_cutting":false,"outputs":[map]}),
        ];
        if cycle == 1 {
            findings.push(json!({"type":"evidence","node":"evidence","report_ref":observations["report_id"],"files":[],"cross_cutting":false,"fix":"Observe the entrance again"}));
        }
        request_changes(&store, task, cycle, json!(findings))?;
        if cycle == 1 {
            let collector = "evidence";
            assert_eq!(
                brief(&store, task, collector)?["sprint_deliverables"]["produces"],
                json!([])
            );
            let witness = Worker::start(&store, task, collector)?;
            let (draft, _) = witness.draft(&store, "The west entrance remains closed.")?;
            assert_eq!(
                witness
                    .publish(&store, &draft, &json!([map]))
                    .unwrap_err()
                    .code(),
                "deliverable_output_wrong_node"
            );
            let report = witness.publish(&store, &draft, &json!([]))?;
            witness.finish(&store, &report)?;
        }
        let fix = format!("_fix_{cycle}_{owner}");
        let assignment = brief(&store, task, &fix)?;
        assert_eq!(assignment["sprint_deliverables"]["produces"], json!([map]));
        assert_eq!(
            brief(&store, task, owner)?["sprint_deliverables"]["produces"],
            json!([index])
        );
        assert!(
            assignment["predecessor_reports"]
                .as_array()
                .is_some_and(|reports| reports
                    .iter()
                    .any(|r| r["report_id"] == previous["report_id"])),
            "{assignment}"
        );
        let routing: Value = store.read(|db| {
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [task],
                |r| r.get(0),
            )?;
            Ok(lifecycle::plan::node_routing(
                &serde_json::from_str(&raw)?,
                &fix,
            ))
        })?;
        assert_eq!(routing["work_kind"], "writing");
        let worker = Worker::start(&store, task, &fix)?;
        let read = worker.call(
            &store,
            "read_report",
            json!({"report_id":previous["report_id"]}),
        )?;
        assert_eq!(read["markdown"], text);
        let previous_body = read["markdown"].as_str().unwrap();
        let authored = previous_body
            .split_once("# Evidence map\n\n")
            .unwrap()
            .1
            .split("\n\n##")
            .next()
            .unwrap();
        let corrected = format!("{authored}\n{correction}");
        let (draft, body) = worker.draft(&store, &corrected)?;
        previous = worker.publish(&store, &draft, &json!([map]))?;
        assert_eq!(previous["artifacts"], json!([map]));
        assert_eq!(previous["sha256"], digest(body.as_bytes()));
        worker.finish(&store, &previous)?;
        assert_eq!(
            store.read(|db| deliverables::producer_issue(&store, db, task, false))?,
            None
        );
        source = fix;
        text = body;
    }
    let final_page = Publisher::new(&store).read_report(
        task,
        previous["report_id"].as_str().unwrap(),
        None,
        4000,
    )?;
    assert_eq!(final_page.markdown, text);
    assert!(final_page.next_cursor.is_none());
    Ok(())
}

#[test]
fn same_node_evidence_keeps_the_accepted_typed_report() -> CoreResult<()> {
    let output = json!({"name":"client-hotpath-map","version":"1","kind":"markdown"});
    let (_path, store, task) = fixture("map", json!([output]))?;
    let producer = Worker::start(&store, &task, "map")?;
    let (draft, _) = producer.draft(&store, "Accepted evidence map.")?;
    let original = producer.publish(&store, &draft, &json!([output]))?;
    producer.finish(&store, &original)?;
    finish_evidence(&store, &task)?;
    request_changes(
        &store,
        &task,
        1,
        json!([{
            "type":"evidence","node":"map","report_ref":original["report_id"],
            "fix":"Run the route smoke test and record its exit status.",
            "files":[],"cross_cutting":false
        }]),
    )?;
    let resumed = brief(&store, &task, "map")?;
    assert_eq!(
        resumed["review_evidence_continuation"]["previous_report"],
        original["report_id"]
    );
    assert_eq!(resumed["sprint_deliverables"]["produces"], json!([]));
    let continuation = Worker::start(&store, &task, "map")?;
    assert_ne!(
        continuation.identity.assignment,
        producer.identity.assignment
    );
    assert!(continuation.identity.read_only);
    let (draft, _) = continuation.draft(&store, "Recorded observed output.")?;
    let evidence = continuation.publish(&store, &draft, &json!([]))?;
    continuation.finish(&store, &evidence)?;
    assert_eq!(
        store.read(|db| deliverables::producer_issue(&store, db, &task, false))?,
        None
    );
    Ok(())
}

#[test]
fn evidence_for_map_is_read_by_the_author_of_its_replacement() -> CoreResult<()> {
    let output = json!({"name":"client-hotpath-map","version":"1","kind":"markdown"});
    let (_path, store, task) = fixture("map", json!([output]))?;
    let task = task.as_str();
    let sibling = Worker::start(&store, task, "evidence")?;
    let (other, _) = sibling.draft(&store, "Unrelated observation.")?;
    let other = sibling.publish(&store, &other, &json!([]))?;
    sibling.finish(&store, &other)?;
    let original_fact = "Initial route: open the client dashboard.";
    let original = Worker::start(&store, task, "map")?;
    let (draft, original_bytes) = original.draft(&store, original_fact)?;
    let prior = original.publish(&store, &draft, &json!([output]))?;
    original.finish(&store, &prior)?;
    request_changes(
        &store,
        task,
        1,
        json!([{
            "type":"evidence","node":"map","report_ref":prior["report_id"],"republish":[output],
            "fix":"Collect the missing route observation and republish client-hotpath-map v1 Markdown.",
            "files":[],"cross_cutting":false
        }]),
    )?;
    let collector = "map";
    assert_eq!(
        brief(&store, task, collector)?["sprint_deliverables"]["produces"],
        json!([])
    );
    let witness = Worker::start(&store, task, collector)?;
    let observed_fact = "Observed route: open the dashboard, then select the retry-tab.";
    let (draft, evidence_bytes) = witness.draft(&store, observed_fact)?;
    assert_eq!(
        witness
            .publish(&store, &draft, &json!([output]))
            .unwrap_err()
            .code(),
        "deliverable_output_wrong_node"
    );
    let observation = witness.publish(&store, &draft, &json!([]))?;
    witness.finish(&store, &observation)?;
    let nodes = store.read(|db| {
        let mut stmt = db.prepare("SELECT node_id FROM runtime_nodes WHERE task_id=? AND revision=1 AND stage='execution' AND status='pending'")?;
        let nodes = stmt.query_map([task], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(nodes)
    })?;
    let writers: Vec<_> = nodes
        .iter()
        .map(|node| Ok((node, brief(&store, task, node)?)))
        .collect::<CoreResult<Vec<_>>>()?
        .into_iter()
        .filter(|(_, brief)| brief["sprint_deliverables"]["produces"] == json!([output]))
        .collect();
    assert_eq!(
        writers.len(),
        1,
        "expected one assigned publisher after evidence collection; pending nodes {nodes:?}"
    );
    let (node, assignment) = &writers[0];
    let refs = assignment["predecessor_reports"].as_array().unwrap();
    let author = Worker::start(&store, task, node)?;
    let mut paragraphs = vec![];
    for (report, expected) in [(&prior, &original_bytes), (&observation, &evidence_bytes)] {
        assert!(refs.iter().any(|r| r["report_id"] == report["report_id"]));
        let page = author.call(
            &store,
            "read_report",
            json!({"report_id":report["report_id"]}),
        )?;
        assert_eq!(page["markdown"], expected.as_str());
        paragraphs.push(
            page["markdown"]
                .as_str()
                .unwrap()
                .split_once("# Evidence map\n\n")
                .unwrap()
                .1
                .lines()
                .next()
                .unwrap()
                .to_owned(),
        );
    }
    let (draft, expected) = author.draft(&store, &paragraphs.join("\n"))?;
    let result = author.publish(&store, &draft, &json!([output]))?;
    assert_eq!(result["artifacts"], json!([output]));
    assert_eq!(result["sha256"], digest(expected.as_bytes()));
    author.finish(&store, &result)?;
    assert_eq!(
        store.read(|db| deliverables::producer_issue(&store, db, task, false))?,
        None
    );
    let bytes = Publisher::new(&store).read_report(
        task,
        result["report_id"].as_str().unwrap(),
        None,
        4000,
    )?;
    assert!(bytes.next_cursor.is_none());
    assert_eq!(bytes.markdown, expected);
    assert!(bytes.markdown.contains(original_fact) && bytes.markdown.contains(observed_fact));
    Ok(())
}

/// A reviewer asks for a document repair without a typed output claim. The repair is
/// the runtime-created continuation of the producer, so its publication of exactly the
/// producer's output resolves from that lineage: the authoritative deliverable is the
/// corrected report and no stale-publication cycle follows. Another node's claim and a
/// replay are unaffected.
#[test]
fn review_repair_without_an_output_claim_resolves_authority_from_its_lineage() -> CoreResult<()> {
    let output = json!({"name":"guide","version":"1","kind":"markdown"});
    let (_root, store, task) = fixture("guide", json!([output]))?;
    let task = task.as_str();
    let owner = Worker::start(&store, task, "guide")?;
    let (draft, _) = owner.draft(&store, "Original guide.")?;
    let prior = owner.publish(&store, &draft, &json!([output]))?;
    owner.finish(&store, &prior)?;
    // An unrelated sibling never acquires the producer's authority.
    let sibling = Worker::start(&store, task, "evidence")?;
    let (other, _) = sibling.draft(&store, "Observation.")?;
    assert_eq!(
        sibling
            .publish(&store, &other, &json!([output]))
            .unwrap_err()
            .code(),
        "deliverable_output_wrong_node"
    );
    let observation = sibling.publish(&store, &other, &json!([]))?;
    sibling.finish(&store, &observation)?;
    request_changes(
        &store,
        task,
        1,
        json!([{"node":"guide","files":["docs/guide.md"],"cross_cutting":false,"fix":"Update the guide."}]),
    )?;
    let fix = "_fix_1_guide";
    assert_eq!(
        brief(&store, task, fix)?["sprint_deliverables"]["produces"],
        json!([])
    );
    let repair = Worker::start(&store, task, fix)?;
    let (draft, bytes) = repair.draft(&store, "Corrected guide.")?;
    let corrected = repair.publish(&store, &draft, &json!([output]))?;
    assert_eq!(corrected["artifacts"], json!([output]));
    assert_eq!(corrected["sha256"], digest(bytes.as_bytes()));
    repair.finish(&store, &corrected)?;
    store.read(|db| {
        let binding: String = db.query_row(
            "SELECT json_extract(plan_json,'$.typed_output_bindings[0].node') FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?;
        assert_eq!(binding, fix);
        let count = |kind: &str| -> i64 {
            db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
                (task, kind),
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count("TYPED_OUTPUT_AUTHORITY_RESOLVED"), 1);
        // Only the sibling's own refused claim is a conflict; the repair recorded none.
        assert_eq!(count("DELIVERABLE_OUTPUT_OWNERSHIP_CONFLICT"), 1);
        Ok(())
    })?;
    assert_eq!(
        store.read(|db| deliverables::producer_issue(&store, db, task, false))?,
        None
    );
    Ok(())
}

/// A review repair whose typed publication is refused (its lineage cannot be verified)
/// completes with an untyped copy. The runtime fails that attempt into the existing
/// coordinator handoff immediately, before any review of the stale binding; a repair
/// whose authority resolves, and a node that never claimed the output, are unaffected.
#[test]
fn refused_repair_publication_raises_the_coordinator_requirement_immediately() -> CoreResult<()> {
    let output = json!({"name":"guide","version":"1","kind":"markdown"});
    let (_root, store, task) = fixture("guide", json!([output]))?;
    let task = task.as_str();
    let owner = Worker::start(&store, task, "guide")?;
    let (draft, _) = owner.draft(&store, "Original guide.")?;
    let prior = owner.publish(&store, &draft, &json!([output]))?;
    owner.finish(&store, &prior)?;
    finish_evidence(&store, task)?;
    request_changes(
        &store,
        task,
        1,
        json!([{"node":"guide","files":["docs/guide.md"],"cross_cutting":false,"fix":"Update the guide."}]),
    )?;
    let lineage = |revision: i64| {
        store.write(|db| {
            db.execute(
                "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.revision',?)
                 WHERE task_id=? AND type='REVIEW_CHANGES_REQUESTED'",
                (revision, task),
            )?;
            Ok(())
        })
    };
    let status = |node: &str| -> String {
        store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT status FROM runtime_nodes WHERE task_id=? AND node_id=?",
                    (task, node),
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    };
    let count = |kind: &str| -> i64 {
        store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
                    (task, kind),
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    };
    let repair = Worker::start(&store, task, "_fix_1_guide")?;
    let (draft, _) = repair.draft(&store, "Corrected guide.")?;
    lineage(99)?;
    assert_eq!(
        repair
            .publish(&store, &draft, &json!([output]))
            .unwrap_err()
            .code(),
        "deliverable_output_wrong_node"
    );
    assert_eq!(count("HANDOFF_COORDINATOR_REQUIRED"), 0);
    lineage(1)?;
    let untyped = repair.publish(&store, &draft, &json!([]))?;
    repair.finish(&store, &untyped)?;
    // The attempt failed into the handoff; no review of the stale binding was scheduled.
    assert_eq!(status("_fix_1_guide"), "failed");
    assert_eq!(count("WORKER_FAILED"), 1);
    let raised = store.write(|db| {
        cortex_core::lifecycle::obstacles::return_handoff_to_coordinator_tx(db, task)
    })?;
    assert!(raised);
    let required: Value = store.read(|db| {
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='HANDOFF_COORDINATOR_REQUIRED'",
            [task],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    })?;
    assert_eq!(required["node"], "_fix_1_guide");
    assert_eq!(required["blocker"]["kind"], "other_role_work");
    assert!(
        required["blocker"]["detail"]
            .as_str()
            .unwrap()
            .contains("guide v1")
    );
    assert_eq!(count("DELIVERABLE_OUTPUT_OWNERSHIP_CONFLICT"), 1);
    // A repeated pass raises nothing new.
    assert!(!store.write(|db| {
        cortex_core::lifecycle::obstacles::return_handoff_to_coordinator_tx(db, task)
    })?);
    assert_eq!(count("HANDOFF_COORDINATOR_REQUIRED"), 1);
    Ok(())
}

/// A repair whose first typed claim was refused but whose lineage verifies on the retry
/// owns the output, so the earlier refusal does not fail the attempt.
#[test]
fn repair_that_later_owns_its_output_is_not_escalated() -> CoreResult<()> {
    let output = json!({"name":"guide","version":"1","kind":"markdown"});
    let (_root, store, task) = fixture("guide", json!([output]))?;
    let task = task.as_str();
    let owner = Worker::start(&store, task, "guide")?;
    let (draft, _) = owner.draft(&store, "Original guide.")?;
    let prior = owner.publish(&store, &draft, &json!([output]))?;
    owner.finish(&store, &prior)?;
    finish_evidence(&store, task)?;
    request_changes(
        &store,
        task,
        1,
        json!([{"node":"guide","files":["docs/guide.md"],"cross_cutting":false,"fix":"Update the guide."}]),
    )?;
    let lineage = |revision: i64| {
        store.write(|db| {
            db.execute(
                "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.revision',?)
                 WHERE task_id=? AND type='REVIEW_CHANGES_REQUESTED'",
                (revision, task),
            )?;
            Ok(())
        })
    };
    let repair = Worker::start(&store, task, "_fix_1_guide")?;
    let (draft, _) = repair.draft(&store, "Corrected guide.")?;
    lineage(99)?;
    assert_eq!(
        repair
            .publish(&store, &draft, &json!([output]))
            .unwrap_err()
            .code(),
        "deliverable_output_wrong_node"
    );
    lineage(1)?;
    let corrected = repair.publish(&store, &draft, &json!([output]))?;
    repair.finish(&store, &corrected)?;
    let status: String = store.read(|db| {
        Ok(db.query_row(
            "SELECT status FROM runtime_nodes WHERE task_id=? AND node_id='_fix_1_guide'",
            [task],
            |r| r.get(0),
        )?)
    })?;
    assert_eq!(status, "completed");
    Ok(())
}

#[test]
fn blocked_repair_routes_conflicting_publication_to_one_writer() -> CoreResult<()> {
    let output = json!({"name":"writing-skills","version":"1","kind":"markdown"});
    let (root, store, task) = fixture("writing", json!([output]))?;
    let task = task.as_str();
    let owner = Worker::start(&store, task, "writing")?;
    let (draft, old_bytes) = owner.draft(&store, "Old policy.")?;
    let prior = owner.publish(&store, &draft, &json!([output]))?;
    owner.finish(&store, &prior)?;
    let unrelated = Worker::start(&store, task, "evidence")?;
    let (draft, _) = unrelated.draft(&store, "Unrelated completed checks.")?;
    let report = unrelated.publish(&store, &draft, &json!([]))?;
    unrelated.finish(&store, &report)?;
    request_changes(
        &store,
        task,
        1,
        json!([{"node":"writing","files":["docs/policy.md"],"cross_cutting":false,"fix":"Correct the policy."}]),
    )?;
    let repair = Worker::start(&store, task, "_fix_1_writing")?;
    let (draft, _) = repair.draft(&store, "The policy now specifies the corrected behavior.")?;
    // A repair whose review lineage cannot be verified gets no publication authority
    // (the review record names another revision while it publishes), so the refusal and
    // the independent-review recovery below stay covered. The verified-lineage case is
    // `review_repair_without_an_output_claim_resolves_authority_from_its_lineage`.
    let lineage = |revision: i64| {
        store.write(|db| {
            db.execute(
                "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.revision',?)
                 WHERE task_id=? AND type='REVIEW_CHANGES_REQUESTED'",
                (revision, task),
            )?;
            Ok(())
        })
    };
    lineage(99)?;
    assert_eq!(
        repair
            .publish(&store, &draft, &json!([output]))
            .unwrap_err()
            .code(),
        "deliverable_output_wrong_node"
    );
    lineage(1)?;
    let corrected = repair.publish(&store, &draft, &json!([]))?;
    // The runtime fails a repair refused its output into the coordinator handoff at once
    // (`refused_repair_publication_raises_the_coordinator_requirement_immediately`). This
    // test follows the path after the coordinator already declined that handoff for the
    // assignment, where the independent review reroutes the conflicting publication.
    store.write(|db| {
        lifecycle::event_tx(
            db,
            task,
            "HANDOFF_COORDINATOR_FALLBACK",
            json!({"reason":"deliverable_output_requires_producer","revision":1,
                "node":"_fix_1_writing","assignment_ref":"_fix_1_writing"}),
        )
    })?;
    repair.finish(&store, &corrected)?;
    review_result(
        &store,
        task,
        2,
        json!([{"type":"evidence","node":"writing","report_ref":prior["report_id"],"files":[],"cross_cutting":false,"fix":"Publish the corrected handoff for both consumers."}]),
        "BLOCK",
    )?;
    let publisher = "_fix_2_writing";
    store.read(|db| {
        let pending:Vec<String> = db.prepare("SELECT node_id FROM runtime_nodes WHERE task_id=? AND status='pending'")?
            .query_map([task],|r|r.get(0))?.collect::<Result<_,_>>()?;
        assert_eq!(pending,[publisher]);
        let authorized = db.prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='TARGETED_REVIEW_REPAIR_ASSIGNED'
             AND json_extract(payload_json,'$.cycle')=2",
        )?.query_map([task], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(authorized.len(), 1);
        let decision: Value = serde_json::from_str(&authorized[0])?;
        assert_eq!(decision["revision"], 1);
        assert_eq!(decision["review"], "_review_2");
        assert_eq!(decision["fixes"], json!([publisher]));
        assert_eq!(lifecycle::domain::task_tx(db,task)?.1,1);
        assert_eq!(db.query_row("SELECT json_extract(result_json,'$.report_ref') FROM runtime_nodes WHERE task_id=? AND node_id='evidence'",
            [task], |r|r.get::<_,String>(0))?,report["report_id"].as_str().unwrap());
        Ok(())
    })?;
    let assignment = brief(&store, task, publisher)?;
    assert_eq!(
        assignment["sprint_deliverables"]["produces"],
        json!([output])
    );
    let refs = assignment["predecessor_reports"].as_array().unwrap();
    assert!(refs.iter().any(|r| r["report_id"] == prior["report_id"]));
    assert!(
        refs.iter()
            .any(|r| r["report_id"] == corrected["report_id"])
    );
    let writer = Worker::start(&store, task, publisher)?;
    let original = writer.call(
        &store,
        "read_report",
        json!({"report_id":prior["report_id"]}),
    )?;
    assert_eq!(original["markdown"], old_bytes);
    let revised = writer.call(
        &store,
        "read_report",
        json!({"report_id":corrected["report_id"]}),
    )?;
    let (draft, bytes) = writer.draft(&store, revised["markdown"].as_str().unwrap())?;
    let swap = |id: &Value| {
        store.write(|db| {
        db.execute("UPDATE runtime_nodes SET result_json=json_set(result_json,'$.report_ref',?) WHERE task_id=? AND node_id='writing'",(id.as_str(),task))?;
        Ok(())
    })
    };
    swap(&report["report_id"])?;
    assert_eq!(
        writer
            .publish(&store, &draft, &json!([output]))
            .unwrap_err()
            .code(),
        "deliverable_binding_changed"
    );
    swap(&prior["report_id"])?;
    let publication = writer.publish(&store, &draft, &json!([output]))?;
    swap(&report["report_id"])?;
    assert_eq!(
        writer.finish(&store, &publication).unwrap_err().code(),
        "deliverable_binding_changed"
    );
    swap(&prior["report_id"])?;
    writer.finish(&store, &publication)?;
    assert_eq!(publication["artifacts"], json!([output]));
    assert_eq!(publication["sha256"], digest(bytes.as_bytes()));
    assert_eq!(
        Publisher::new(&store)
            .read_report(task, prior["report_id"].as_str().unwrap(), None, 4000)?
            .markdown,
        old_bytes
    );
    assert_eq!(
        store.read(|db| deliverables::producer_issue(&store, db, task, false))?,
        None
    );
    let producer_card: String = store.read(|db| {
        Ok(db.query_row(
            "SELECT task_id FROM workspace_executions WHERE runtime_task_id=?",
            [task],
            |r| r.get(0),
        )?)
    })?;
    let mut consumers = Vec::new();
    for key in ["outline", "screenplay"] {
        let command = json!({"protocol":{"major":1,"minor":8},"requestId":key,"projectId":"p","actorId":"owner",
            "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":"Read the writing handoff","checkout":{"kind":"main"}}});
        let draft = workspace::create_draft(&store, "p", "owner", &command)?.receipt;
        let card = draft["target"].as_str().unwrap();
        store.write(|db| {
            let contract=json!({"sprintDeliverables":{"sprintId":"s","consumes":[{"from":producer_card,
                "name":"writing-skills","version":"1","kind":"markdown"}]}});
            db.execute("INSERT INTO workspace_task_options VALUES (?,?) ON CONFLICT(task_id) DO UPDATE SET options_json=excluded.options_json",
                (card,contract.to_string()))?;
            assert_eq!(deliverables::ready(&store,db,"p",card)?.unwrap_err().code,"deliverable_producer_unsettled");
            Ok(())
        })?;
        consumers.push(draft);
    }
    // Complete the review and verification of the corrected bytes before starting either consumer.
    let bytes_digest = publication["sha256"].clone();
    let published_path = store
        .key()
        .directory()
        .join(task)
        .join(format!("{}.md", publication["report_id"].as_str().unwrap()));
    let expected = root.0.join("expected.md");
    std::fs::write(&expected, &bytes)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let observe = || runtime.block_on(crate::native_effects::observe(root.0.clone()));
    let snapshot = observe()?;
    let argv = json!(["cmp", expected, published_path]);
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',plan_json=json_set(plan_json,'$.verification',json(?)) WHERE task_id=?",
            (json!([argv]).to_string(),task))?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'_review_3','worker-code-reviewer','Review','[]','[]','review','pending',NULL,NULL)",[task])?;
        Ok(())
    })?;
    let reviewer = Worker::start(&store, task, "_review_3")?;
    store.write(|db| {
        lifecycle::completion::start_review_tx(db, task, "_review_3", &snapshot)?;
        for (node, model) in [
            (publisher, "writer-fixture"),
            ("_review_3", "reviewer-fixture"),
        ] {
            lifecycle::event_tx(
                db,
                task,
                "NATIVE_ROUTE_SELECTED",
                json!({"revision":1,"node":node,"assignment_ref":node,"model":model}),
            )?;
        }
        Ok(())
    })?;
    let page = reviewer.call(
        &store,
        "read_report",
        json!({"report_id":publication["report_id"]}),
    )?;
    assert_eq!(page["markdown"], bytes);
    let mut report = format!(
        "# Review of corrected bytes\n\nThe writing-skills v1 report {} matches the corrected Markdown for both consumers.\n",
        publication["report_id"].as_str().unwrap()
    );
    for section in
        cortex_core::assignment_brief::skeleton("worker-code-reviewer", "review")["sections"]
            .as_array()
            .unwrap()
    {
        report.push_str(&format!(
            "\n{}\n\nChecked the revised handoff.\n",
            section["heading"].as_str().unwrap()
        ));
    }
    crate::native_results::submit(
        &store,
        &reviewer.channel,
        &reviewer.identity,
        &json!({"report":report,"summary":"Reviewed revised handoff.","checks":[],"verdict":"APPROVE",
            "goal_coverage":[{"id":"publication","delivered":true}],"request_key":"approve"}),
        observe()?,
        &[],
    )?;
    let status = std::process::Command::new("cmp")
        .arg(expected)
        .arg(published_path)
        .status()?;
    assert!(status.success());
    store.write(|db| {
        close_session(db, &reviewer.channel)?;
        review::advance_tx(db,task)?;
        let review_id:i64=db.query_row("SELECT max(id) FROM runtime_events WHERE task_id=? AND type='WORKER_COMPLETED'",[task],|r|r.get(0))?;
        let epoch:i64=db.query_row("SELECT epoch FROM task_owners WHERE task_id=?",[task],|r|r.get(0))?;
        let receipt=json!({"argv":argv,"receipt_ref":"fixture:compare","complete":true,"exit_code":status.code(),
            "owner_epoch":epoch,"revision":1,"revision_digest":snapshot.project_digest,"review_event":review_id});
        db.execute("INSERT INTO runtime_requests VALUES (?,'compare','runtime-verifier','verification_command','fixture',?)",(task,receipt.to_string()))?;
        assert!(lifecycle::completion::record_verification_tx(db,task,&["compare".into()],&snapshot)?);
        let coordinator = channels::issue_tx(db,task,&task_owner(db,task)?,channels::Principal::Coordinator)?;
        channels::bind_session_tx(db,&coordinator,"publication-summary")?;
        let identity = channels::authenticate(db,&coordinator.channel_id,coordinator.secret(),true)?;
        assert_eq!(identity.role, "coordinator");
        let outcomes = json!([{"id":"publication","status":"done","evidence":format!(
            "The reviewed writing-skills v1 report {} (SHA-256 {}) matched the corrected Markdown byte for byte in cmp, receipt {}.",
            publication["report_id"].as_str().unwrap(), bytes_digest.as_str().unwrap(), receipt["receipt_ref"].as_str().unwrap()
        )}]);
        let summary = lifecycle::reconciliation::submit_synthesis_tx(
            db, &identity.task, &json!({"text":"Published the corrected writing guide and checked its contents.","outcomes":outcomes}),
        )?;
        assert_eq!(summary["recorded"], true);
        let saved: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='SYNTHESIS_SUBMITTED'",
            [task], |row| row.get(0),
        )?;
        let saved: Value = serde_json::from_str(&saved)?;
        assert_eq!(saved["outcomes"], outcomes);
        assert!(lifecycle::reconciliation::goal_met(db, task, &saved)?);
        close_session(db, &coordinator)?;
        // Seed the consumer readiness boundary. In-process workers have no host
        // process observations for the desktop completion gate.
        assert_eq!(db.execute("UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id=? AND state='RECONCILING' AND synthesis IS NOT NULL",[task])?,1);
        lifecycle::event_tx(db,task,"TASK_STATE_CHANGED",json!({"previous":"RECONCILING","state":"COMPLETED"}))?;
        Ok(())
    })?;
    for draft in consumers {
        let card = draft["target"].as_str().unwrap();
        let start = json!({"protocol":{"major":1,"minor":8},"requestId":format!("start-{card}"),"projectId":"p","actorId":"owner",
            "operation":"tasks.start","target":card,"expectedVersion":draft["entityVersion"],"ownerEpoch":null,"payload":{}});
        let consumer = workspace::start_native(&store, "p", "owner", &start)?;
        let input = store.read(|db| {
            deliverables::read_for_consumer(
                &store,
                db,
                consumer["task"].as_str().unwrap(),
                &producer_card,
                "writing-skills",
                "1",
            )
        })?;
        assert_eq!(input["binding"]["report_id"], publication["report_id"]);
        assert_eq!(input["binding"]["sha256"], bytes_digest);
    }
    Ok(())
}
