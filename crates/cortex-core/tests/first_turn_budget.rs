//! A worker's first turn is bounded: required predecessor reports arrive as runtime
//! digests that satisfy the reading requirement, owner messages are delivered once,
//! and the worker capsule carries history as ids with one-line summaries.
mod support;
use cortex_core::{
    assignment_brief::constraints,
    lifecycle::{self, TaskMachine},
    recovery_context::{snapshot_for, snapshot_untrimmed_for, WORKER_CAPSULE_CHARS},
    report_digest, required_reports,
};
use serde_json::{json, Value};
use support::*;

const REPORT: &str = "# Probe findings\n\nIntro line.\n\n## Findings\nThe gate fails on namespace launch.\n\n## Risks and remaining work\nThe PR12 baseline is still unproven.\n\n## Appendix\nlong tail\n";
const SHA: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const ID: &str = "r_aaaaaaaaaaaa";

fn seed(s: &cortex_core::Store, result: Value) {
    TaskMachine::new(s).create("t", "Goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO reports(id,task_id,kind,filename,created_at) VALUES (?,'t','report','a.md','0')", [ID])?;
        db.execute("INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes) VALUES (?,'Probe findings','Edition summary','x','0',?,500)", (ID, SHA))?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'scan','worker-explorer','Scan','[]','[\"src\"]','execution','completed','a1',?)",
            [result.to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'build','worker-backend-dev','Build','[\"scan\"]','[\"src\"]','execution','running','a2',NULL)", [])?;
        Ok(())
    })
    .unwrap();
}

fn done_result() -> Value {
    json!({"report_ref":ID,"summary":"The gate fails on namespace launch.","assignment_outcome":"completed",
        "remaining":["Prove the PR12 baseline"],
        "checks":[{"name":"unit","outcome":"passed"},{"name":"live","outcome":"not_run","blocker":"needs a display"}]})
}

#[test]
fn the_digest_is_built_from_records_bounded_and_marks_open_sections_essential() {
    let p = Project::new();
    let s = p.open();
    seed(&s, done_result());
    let (digest, essential) = s
        .read(|db| report_digest::build(db, "t", ID, SHA, Some(REPORT)))
        .unwrap();
    assert_eq!(digest["conclusion"], "The gate fails on namespace launch.");
    assert_eq!(digest["node"], "scan");
    assert_eq!(digest["open"]["remaining"], "Prove the PR12 baseline");
    assert_eq!(digest["open"]["checks"][0]["name"], "live");
    assert_eq!(digest["verified_checks"]["passed"], 1);
    assert_eq!(digest["sections"][0]["heading"], "Probe findings");
    assert!(digest["sections"].as_array().unwrap().len() >= 4);
    assert!(digest.to_string().chars().count() <= report_digest::DIGEST_CHARS);
    assert!(digest.get("truncated").is_none());
    // The open-items section is the only essential one, with its exact character range.
    let start = REPORT.find("## Risks").unwrap() as u64;
    let end = REPORT.find("## Appendix").unwrap() as u64;
    assert_eq!(essential, vec![(start, end)]);
    assert_eq!(digest["essential"][0], json!({"start":start,"end":end}));
    // Nothing open: nothing essential.
    let mut clean = done_result();
    clean["remaining"] = json!([]);
    clean["checks"] = json!([{"name":"unit","outcome":"passed"}]);
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET result_json=? WHERE node_id='scan'",
            [clean.to_string()],
        )?;
        Ok(())
    })
    .unwrap();
    let (digest, essential) = s
        .read(|db| report_digest::build(db, "t", ID, SHA, Some(REPORT)))
        .unwrap();
    assert!(essential.is_empty() && digest.get("open").is_none());
}

#[test]
fn an_oversized_digest_is_cut_with_a_marker_naming_the_original_size_and_source() {
    let p = Project::new();
    let s = p.open();
    let mut result = done_result();
    result["summary"] = json!("S".repeat(900));
    result["remaining"] = json!(["R".repeat(900)]);
    result["blocker"] = json!("B".repeat(900));
    result["checks"] = json!((0..20)
        .map(|n| json!({"name":format!("check number {n} {}", "n".repeat(80)),"outcome":"failed"}))
        .collect::<Vec<_>>());
    seed(&s, result);
    let many: String = (0..40)
        .map(|n| format!("## Section {n} with a rather long heading text to take space\nbody\n"))
        .collect();
    let (digest, _) = s
        .read(|db| report_digest::build(db, "t", ID, SHA, Some(&many)))
        .unwrap();
    assert!(
        digest.to_string().chars().count() <= report_digest::DIGEST_CHARS,
        "{digest}"
    );
    assert_eq!(digest["truncated"], true);
    assert!(
        digest["truncated_detail"]["original_characters"]
            .as_u64()
            .unwrap()
            > 1_500
    );
    assert_eq!(digest["truncated_detail"]["source"]["report_id"], ID);
    assert!(!digest["truncated_detail"]["dropped"]
        .as_array()
        .unwrap()
        .is_empty());
}

fn required_entry() -> Value {
    json!({"report_id":ID,"sha256":SHA,"binding_event":0,"available":true})
}

fn page(db: &rusqlite::Connection, start: u64, end: u64, channel: &str) {
    lifecycle::event_tx(
        db,
        "t",
        "REPORT_PAGE_READ",
        json!({"assignment_ref":"a2","channel_id":channel,"attempt":"x1","report_id":ID,"sha256":SHA,
            "start_character":start,"end_character":end,"total_characters":500,
            "cursor":null,"next_cursor":null,"required_inline":true}),
    )
    .unwrap();
}

fn receipt(db: &rusqlite::Connection, channel: &str, attempt: &str, essential: Value) {
    lifecycle::event_tx(
        db,
        "t",
        required_reports::DIGEST_EVENT,
        json!({"assignment_ref":"a2","channel_id":channel,"attempt":attempt,"report_id":ID,
            "sha256":SHA,"essential":essential}),
    )
    .unwrap();
}

#[test]
fn the_digest_receipt_satisfies_a_whole_report_except_its_essential_sections() {
    let p = Project::new();
    let s = p.open();
    seed(&s, done_result());
    let coverage = |channel: &str| {
        s.read(|db| {
            required_reports::read_coverage(
                db,
                "t",
                "a2",
                channel,
                "x1",
                &required_entry(),
                Some(500),
            )
        })
        .unwrap()
    };
    // Without a receipt the whole report must be read.
    let none = coverage("c1");
    assert!(!none.complete && !none.digest);
    // A receipt for another channel or attempt is not this worker's reading.
    s.write(|db| {
        receipt(db, "other", "x1", json!([]));
        receipt(db, "c1", "x-other", json!([]));
        Ok(())
    })
    .unwrap();
    assert!(!coverage("c1").complete);
    // A receipt without essential sections satisfies the requirement.
    s.write(|db| {
        receipt(db, "c1", "x1", json!([]));
        Ok(())
    })
    .unwrap();
    let done = coverage("c1");
    assert!(done.complete && done.digest && done.missing.is_empty());
    // A receipt with an essential range leaves exactly that range to read.
    s.write(|db| {
        receipt(db, "c2", "x1", json!([{"start":100,"end":220}]));
        Ok(())
    })
    .unwrap();
    let open = coverage("c2");
    assert!(!open.complete && open.digest);
    assert_eq!(open.missing, vec![100..220]);
    s.write(|db| {
        page(db, 100, 160, "c2");
        Ok(())
    })
    .unwrap();
    assert_eq!(coverage("c2").missing, vec![160..220]);
    s.write(|db| {
        page(db, 160, 230, "c2");
        Ok(())
    })
    .unwrap();
    assert!(coverage("c2").complete);
    // A planner-specified section is never replaced by a digest.
    let mut section = required_entry();
    section["section"] = json!({"start":0,"end":50});
    let sectioned = s
        .read(|db| required_reports::read_coverage(db, "t", "a2", "c1", "x1", &section, Some(500)))
        .unwrap();
    assert!(!sectioned.complete && !sectioned.digest);
}

#[test]
fn older_owner_messages_are_ids_with_one_line_summaries_and_the_newest_stay_whole() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "Goal", "owner").unwrap();
    s.write(|db| {
        for n in 0..6 {
            lifecycle::event_tx(
                db,
                "t",
                "USER_STEERING",
                json!({"text":format!("Message {n}: {}", "x".repeat(900))}),
            )?;
        }
        lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"text":"Short older rule."}),
        )?;
        Ok(())
    })
    .unwrap();
    let c = s.read(|db| constraints(db, "t")).unwrap();
    assert_eq!(c["owner_messages"].as_array().unwrap().len(), 3);
    assert!(c["owner_messages"][2]["text"]
        .as_str()
        .unwrap()
        .contains("Short older rule."));
    let earlier = c["earlier_owner_messages"].as_array().unwrap();
    assert_eq!(earlier.len(), 4);
    assert!(earlier[0]["summary"].as_str().unwrap().chars().count() <= 120);
    assert!(earlier[0]["size_chars"].as_u64().unwrap() > 900);
    assert!(c.to_string().len() < 6_000);
}

#[test]
fn a_worker_capsule_lists_owner_messages_by_id_and_stays_within_its_budget() {
    let p = Project::new();
    let s = p.open();
    seed(&s, done_result());
    s.write(|db| {
        for n in 0..8 {
            lifecycle::event_tx(
                db,
                "t",
                "USER_STEERING",
                json!({"text":format!("Steering {n}: {}", "y".repeat(1_000))}),
            )?;
        }
        Ok(())
    })
    .unwrap();
    let full = s
        .read(|db| snapshot_untrimmed_for(db, "t", Some("a2")))
        .unwrap();
    let worker = s.read(|db| snapshot_for(db, "t", Some("a2"))).unwrap();
    assert!(full["constraints"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["payload"]["text"].is_string() || r["payload"]["text"].is_object()));
    // Owner messages are in the brief, not repeated here: ids and one-line summaries only.
    let index = &worker["constraints"];
    assert!(index["total"].as_u64().unwrap() >= 8);
    assert!(
        index["index"][0]["summary"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= 90
    );
    assert!(!worker.to_string().contains(&"y".repeat(200)));
    assert!(worker["retained_user_messages"]["index"].is_array());
    assert!(worker["retained_decisions"]["index"].is_array());
    assert_eq!(
        worker["worker_capsule"]["owner_messages_and_goal"]
            .as_str()
            .is_some(),
        true
    );
    // The current plan's own node keeps its detail; the capsule is far smaller.
    assert!(worker.to_string().len() < full.to_string().len());
    assert!(worker.to_string().chars().count() <= WORKER_CAPSULE_CHARS);
    assert!(worker.get("capsule_budget").is_none());
    // A coordinator capsule is not reduced.
    let coordinator = s.read(|db| snapshot_for(db, "t", None)).unwrap();
    assert!(coordinator["constraints"].is_array());
}

#[test]
fn a_worker_capsule_over_budget_drops_sections_to_counts_with_a_truncation_marker() {
    let p = Project::new();
    let s = p.open();
    seed(&s, done_result());
    s.write(|db| {
        // The worker's own objective is never reduced, so a long one forces the budget.
        db.execute("UPDATE runtime_nodes SET objective=? WHERE node_id='build'", ["O".repeat(16_000)])?;
        for n in 0..6 {
            db.execute(
                "INSERT INTO pending_questions(id,task_id,dedup_key,text,answer_text,status,created_at)
                 VALUES (?,'t',?,'Which route?',?,'answered',?)",
                (format!("q{n}"), format!("k{n}"), "A".repeat(300), n.to_string()),
            )?;
        }
        Ok(())
    })
    .unwrap();
    let worker = s.read(|db| snapshot_for(db, "t", Some("a2"))).unwrap();
    let budget = &worker["capsule_budget"];
    assert_eq!(budget["limit"], WORKER_CAPSULE_CHARS);
    assert!(budget["original_characters"].as_u64().unwrap() > WORKER_CAPSULE_CHARS as u64);
    if budget["truncated"] == true {
        let dropped = budget["dropped"].as_array().unwrap();
        assert!(!dropped.is_empty());
        for section in dropped {
            assert_eq!(worker[section.as_str().unwrap()]["omitted_for_size"], true);
        }
    }
    // The complete own objective survives every reduction.
    let own = worker["current_nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["assignment"] == "a2")
        .unwrap();
    assert_eq!(own["objective"].as_str().unwrap().len(), 16_000);
}

#[test]
fn a_brief_over_budget_sheds_reference_material_and_says_so() {
    use cortex_core::assignment_brief::{bound, BRIEF_CHARS};
    let mut small = json!({"objective":"Build it","scope":["src"]});
    let before = small.clone();
    bound(&mut small);
    assert_eq!(small, before, "a brief within budget is untouched");
    let mut brief = json!({"objective":"O".repeat(2_000),"scope":["src"],
        "coordinator_context":{"facts":["F".repeat(5_000)]},
        "predecessor_digest":[{"node":"scan","summary":"S".repeat(1_200),
            "changed_files":{"paths":(0..20).map(|n| format!("src/file_{n}.rs")).collect::<Vec<_>>(),"total":20}}],
        "constraints":{"owner_messages":[{"event_id":9,"text":"Keep it small."}],
            "earlier_owner_messages":(0..20).map(|n| json!({"event_id":n,"summary":"x".repeat(160),
                "size_chars":900,"sha256":"a".repeat(64)})).collect::<Vec<_>>(),
            "owner_decisions":[{"question_id":"q","question":"Q?","answer":"A decision."}]},
        "predecessor_reports":(0..12).map(|n| json!({"report_id":format!("r_{n:012x}"),"title":"T".repeat(150)}))
            .collect::<Vec<_>>()});
    let original = brief.to_string().chars().count();
    assert!(original > BRIEF_CHARS);
    bound(&mut brief);
    let marker = &brief["brief_budget"];
    assert_eq!(marker["truncated"], true);
    assert_eq!(marker["original_characters"], original);
    assert_eq!(marker["limit"], BRIEF_CHARS);
    assert!(!marker["reduced"].as_array().unwrap().is_empty());
    // The assignment and the owner's words are never reduced.
    assert_eq!(brief["objective"].as_str().unwrap().len(), 2_000);
    assert_eq!(
        brief["constraints"]["owner_messages"][0]["text"],
        "Keep it small."
    );
    assert_eq!(
        brief["constraints"]["owner_decisions"][0]["answer"],
        "A decision."
    );
}
