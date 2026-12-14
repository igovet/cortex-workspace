//! Offline size measurement of worker briefs and capsules on a read-only copy of a
//! real store. Not part of the default suite: run it with
//! `CORTEX_MEASURE_DB=<copy of cortex.sqlite3> CORTEX_MEASURE_REPORTS=<report dir>
//! cargo test -p cortex-core --test measure_real_store -- --ignored --nocapture`.
//! Prints sizes only, never report or message bodies.
use cortex_core::{assignment_brief, recovery_context, report_digest};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};

fn percentile(sorted: &[usize], p: f64) -> usize {
    if sorted.is_empty() {
        return 0;
    }
    sorted[(((sorted.len() - 1) as f64) * p).round() as usize]
}

fn summary(label: &str, mut sizes: Vec<usize>) {
    sizes.sort_unstable();
    println!(
        "{label}: n={} median={} p90={} max={}",
        sizes.len(),
        percentile(&sizes, 0.5),
        percentile(&sizes, 0.9),
        sizes.last().copied().unwrap_or(0)
    );
}

fn len(v: &Value) -> usize {
    v.to_string().len()
}

#[test]
#[ignore]
fn measure_briefs_and_capsules() {
    let path = std::env::var("CORTEX_MEASURE_DB").expect("CORTEX_MEASURE_DB");
    let reports = std::env::var("CORTEX_MEASURE_REPORTS").ok();
    let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut attempts: Vec<(String, String, String, String)> = db
        .prepare(
            "SELECT DISTINCT n.task_id,n.node_id,n.role,n.assignment_ref FROM runtime_nodes n
             WHERE n.assignment_ref IS NOT NULL AND n.stage='execution'",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    attempts.sort();
    let mut capsules_before = vec![];
    let (mut capsules, mut briefs_before, mut briefs_after, mut constraints) =
        (vec![], vec![], vec![], vec![]);
    let mut digests = vec![];
    let mut sections: std::collections::BTreeMap<String, Vec<usize>> = Default::default();
    for (task, node, role, assignment) in attempts {
        let before =
            recovery_context::snapshot_untrimmed_for(&db, &task, Some(&assignment)).unwrap();
        capsules_before.push(len(&before));
        let capsule = recovery_context::snapshot_for(&db, &task, Some(&assignment)).unwrap();
        capsules.push(len(&capsule));
        if let Some(map) = capsule.as_object() {
            for (key, value) in map {
                sections.entry(key.clone()).or_default().push(len(value));
            }
        }
        let c = assignment_brief::constraints(&db, &task).unwrap();
        constraints.push(len(&c));
        let recorded: Option<String> = db
            .query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_WORKER_BRIEF_RETAINED'
                 AND json_extract(payload_json,'$.brief.assignment_ref')=? ORDER BY id DESC LIMIT 1",
                (&task, &assignment),
                |r| r.get(0),
            )
            .ok();
        let Some(recorded) = recorded else { continue };
        let brief: Value = serde_json::from_str(&recorded).unwrap();
        let mut brief = brief["brief"].clone();
        briefs_before.push(len(&brief));
        // Rebuild what the new shape replaces: constraints, and the full required
        // report text as one digest per required report.
        let delivered = brief["required_reports_delivered"].take();
        let mut ids: Vec<(String, String)> = Vec::new();
        for item in delivered["items"].as_array().into_iter().flatten() {
            if let (Some(id), Some(sha)) = (item["report_id"].as_str(), item["sha256"].as_str()) {
                if !ids.iter().any(|(i, _)| i == id) {
                    ids.push((id.into(), sha.into()));
                }
            }
        }
        let mut built = Vec::new();
        for (id, sha) in &ids {
            let filename: Option<String> = db
                .query_row(
                    "SELECT filename FROM reports WHERE task_id=? AND id=?",
                    (&task, id),
                    |r| r.get(0),
                )
                .ok();
            let text = reports
                .as_ref()
                .zip(filename)
                .and_then(|(dir, f)| std::fs::read_to_string(format!("{dir}/{task}/{f}")).ok());
            let (digest, _) = report_digest::build(&db, &task, id, sha, text.as_deref()).unwrap();
            digests.push(len(&digest));
            built.push(digest);
        }
        brief["constraints"] = c;
        if !built.is_empty() {
            brief["required_reports_delivered"] = json!({"digests":built});
        }
        assignment_brief::bound(&mut brief);
        briefs_after.push(len(&brief));
        println!(
            "attempt node={node} role={role} brief before={} after={} capsule={}",
            briefs_before.last().unwrap(),
            briefs_after.last().unwrap(),
            capsules.last().unwrap()
        );
    }
    summary("capsule_before", capsules_before);
    summary("capsule_after", capsules);
    summary("constraints", constraints);
    summary("brief_before", briefs_before);
    summary("brief_after_estimate", briefs_after);
    summary("digest", digests);
    let mut ranked: Vec<(usize, String)> = sections
        .iter()
        .map(|(k, v)| (v.iter().sum::<usize>() / v.len().max(1), k.clone()))
        .collect();
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    for (mean, key) in ranked.into_iter().take(14) {
        println!("capsule section {key}: mean={mean}");
    }
}

/// Coordinator capsule sizes and their largest sections for the newest tasks of a
/// store opened read-only. Run with `CORTEX_MEASURE_DB=<cortex.sqlite3>` (optionally
/// `CORTEX_MEASURE_TASKS=<n>`, default 20) and `-- --ignored --nocapture`. Prints sizes only.
#[test]
#[ignore]
fn measure_coordinator_capsules() {
    let path = std::env::var("CORTEX_MEASURE_DB").expect("CORTEX_MEASURE_DB");
    let limit: i64 = std::env::var("CORTEX_MEASURE_TASKS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(20);
    let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let tasks: Vec<String> = db
        .prepare("SELECT task_id FROM runtime_tasks ORDER BY rowid DESC LIMIT ?")
        .unwrap()
        .query_map([limit], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut capsules = vec![];
    let mut sections: std::collections::BTreeMap<String, Vec<usize>> = Default::default();
    for task in tasks {
        let Ok(capsule) = recovery_context::snapshot(&db, &task) else {
            continue;
        };
        capsules.push(len(&capsule));
        for (key, value) in capsule.as_object().into_iter().flatten() {
            sections.entry(key.clone()).or_default().push(len(value));
        }
        for (key, value) in capsule["plan_summary"].as_object().into_iter().flatten() {
            sections
                .entry(format!("plan_summary.{key}"))
                .or_default()
                .push(len(value));
        }
    }
    summary("coordinator_capsule", capsules);
    let mut ranked: Vec<(usize, usize, String)> = sections
        .iter()
        .map(|(k, v)| {
            let mean = v.iter().sum::<usize>() / v.len().max(1);
            (mean, v.iter().copied().max().unwrap_or(0), k.clone())
        })
        .collect();
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    for (mean, max, key) in ranked {
        println!("coordinator capsule section {key}: mean={mean} max={max}");
    }
}
