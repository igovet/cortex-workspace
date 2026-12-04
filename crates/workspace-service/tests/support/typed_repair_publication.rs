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

struct Worker {
    channel: Credential,
    identity: Identity,
}

impl Worker {
    fn start(store: &Store, task: &str, node: &str) -> CoreResult<Self> {
        store.write(|db| {
            let updated = db.execute(
                "UPDATE runtime_nodes SET status='running',assignment_ref=node_id
                 WHERE task_id=? AND revision=1 AND node_id=? AND status='pending'",
                (task, node),
            )?;
            assert_eq!(updated, 1);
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
            let channel = channels::issue_tx(
                db,
                task,
                &owner,
                channels::Principal::Worker { assignment: node },
            )?;
            channels::bind_session_tx(db, &channel, node)?;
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
            store, &self.channel, &self.identity,
            &json!({"report":report["report_id"],"summary":"Recorded results","request_key":"result","checks":[]}),
            lifecycle::completion::EvidenceSnapshot::default(), &[],
        ).map(|_| ())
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
        "verdict":"REQUEST_CHANGES", "report_ref":report.report_id, "report_digest":report.sha256,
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
        review::advance_tx(db, task)
    })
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
        let mut plan=json!({"tasks":[
            {"id":owner,"role":"worker-general","dependencies":[],"scope":["docs"],
             "work_kind":"writing","competencies":["documentation"],"typed_outputs":outputs},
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
            let collector = "_evidence_1_evidence";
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
    let collector = "_evidence_1_map";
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
