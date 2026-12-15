//! Owner-only view. A retained completion has no new assignment, and review,
//! recovery and repair can add nodes outside the submitted tasks array.
use super::{worker_plan, CoreResult};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

const HISTORY_PAGE: usize = 32;

type Key = (i64, String);

pub(super) fn read(
    db: &Connection,
    task: &str,
    revision: i64,
    reopened: Option<i64>,
    raw: Option<&str>,
    summary: bool,
    before: Option<i64>,
) -> CoreResult<Value> {
    let current = reopened.is_none_or(|r| r < revision);
    let plan: Value = raw
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let mut steps = Vec::<Value>::new();
    let mut aliases = HashMap::<Key, usize>::new();
    let mut reports = HashMap::<String, usize>::new();
    // Read only identities and statuses on the compact path. Returned evidence
    // used to clear the original row in place, so include its recorded receipt.
    let mut statement = db.prepare(
        "WITH steps AS (
          SELECT revision,node_id,status,assignment_ref,json_extract(result_json,'$.report_ref') report,
            CASE WHEN ?4 THEN NULL ELSE json_object('role',role,'objective',objective,
              'dependencies',json(dependencies_json),'scope',json(scope_json),'stage',stage) END detail,
            rowid position,0 prior
          FROM runtime_nodes WHERE task_id=?1 AND revision<=?2
            AND (status='completed' OR (?3 AND revision=?2))
          UNION ALL
          SELECT n.revision,n.node_id,'completed',json_extract(e.payload_json,'$.previous_assignment'),
            json_extract(e.payload_json,'$.previous_report'),
            CASE WHEN ?4 THEN NULL ELSE json_object('role',n.role,'objective',n.objective,
              'dependencies',json(n.dependencies_json),'scope',json(n.scope_json),'stage',n.stage) END,
            n.rowid,e.id
          FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
            AND n.revision=json_extract(e.payload_json,'$.revision')
            AND n.node_id=json_extract(e.payload_json,'$.node')
          WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='REVIEW_EVIDENCE_RETURNED'
            AND json_extract(e.payload_json,'$.previous_status')='completed'
        ) SELECT * FROM steps ORDER BY revision,position,prior=0,prior",
    )?;
    let mut rows = statement.query((task, revision, current, summary))?;
    let mut origins = Vec::new();
    let mut cancelled = HashSet::new();
    let mut done = 0usize;
    while let Some(row) = rows.next()? {
        let rev: i64 = row.get(0)?;
        let id: String = row.get(1)?;
        let status = row.get::<_, String>(2)?;
        if status == "cancelled" {
            cancelled.insert(id);
            continue;
        }
        let completed = status == "completed";
        let assignment: Option<String> = row.get(3)?;
        let report: Option<String> = row.get(4)?;
        let prior: i64 = row.get(7)?;
        let key = (rev, id.clone());
        // Retention copies the original result, never its assignment. Resolve
        // repeated copies to that one row without coalescing distinct reruns.
        if completed && assignment.is_none() {
            if let Some(&index) = report.as_ref().and_then(|r| reports.get(r)) {
                aliases.insert(key, index);
                continue;
            }
        }
        let index = steps.len();
        if completed {
            done += 1;
            if let Some(report) = &report {
                reports.insert(report.clone(), index);
            }
        }
        let mut step = if summary {
            Value::Null
        } else {
            let mut step: Value = serde_json::from_str(&row.get::<_, String>(5)?)?;
            step["id"] = json!(id);
            step["workerId"] = json!(assignment);
            step["completed"] = json!(completed);
            if let Some(report) = report {
                step["reportId"] = json!(report);
            }
            if rev == revision {
                step["competencies"] = plan["routing"][&id]["competencies"].clone();
            }
            step
        };
        if !summary && prior != 0 {
            step["id"] = json!(format!("{id}@event{prior}"));
        } else if !summary {
            if let Some(&old) = aliases.get(&key) {
                step["repairOf"] = json!([steps[old]["id"]]);
            }
        }
        aliases.insert(key, index);
        origins.push(rev);
        steps.push(step);
    }
    // Preserve a submitted preview before dispatch, including on older stores
    // where only the accepted plan is available.
    if current && summary {
        let missing: i64 = db.query_row(
            "SELECT count(*) FROM runtime_tasks t,json_each(t.plan_json,'$.tasks') p
             WHERE t.task_id=? AND json_type(p.value,'$.id')='text'
             AND NOT EXISTS (SELECT 1 FROM runtime_nodes n WHERE n.task_id=t.task_id
               AND n.revision=t.revision AND n.node_id=json_extract(p.value,'$.id'))",
            [task],
            |row| row.get(0),
        )?;
        steps.resize(steps.len() + missing as usize, Value::Null);
    } else if current {
        for node in plan["tasks"].as_array().into_iter().flatten() {
            let Some(id) = node["id"].as_str() else {
                continue;
            };
            if cancelled.contains(id) {
                continue;
            }
            let index = *aliases.entry((revision, id.to_owned())).or_insert_with(|| {
                origins.push(revision);
                steps.push(
                    json!({"id":id,"objective":node["objective"],"role":node["role"],
                    "dependencies":node["dependencies"],"scope":node["scope"]}),
                );
                steps.len() - 1
            });
            steps[index]["competencies"] = node["competencies"].clone();
        }
    }
    if steps.is_empty() {
        return Ok(Value::Null);
    }
    let version: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND type IN (
            'PLAN_ACCEPTED','PLAN_AMENDED','TASK_REOPENED','ASSIGNMENT_CREATED','WORKER_COMPLETED',
            'WORKER_FAILED','REVIEW_EVIDENCE_RETURNED','REVIEW_CHANGES_REQUESTED','REVIEW_RERUN',
            'OUTCOME_EVIDENCE_INVALIDATED','REVIEW_STARTED','ASSIGNMENT_RETRIED')",
        [task],
        |row| row.get(0),
    )?;
    if summary {
        return Ok(json!({"revision":revision,"version":version,"done":done,"total":steps.len()}));
    }
    // The latest incarnation keeps its submitted id. Only disambiguate a
    // previous completion when that id actually names different work now.
    let mut seen = HashSet::new();
    for (index, step) in steps.iter_mut().enumerate().rev() {
        let id = step["id"].as_str().unwrap_or_default();
        if !seen.insert(id.to_owned()) {
            step["id"] = json!(format!("{id}@step{index}"));
        }
    }
    let ids: HashMap<_, _> = aliases
        .iter()
        .map(|(key, &i)| (key.clone(), steps[i]["id"].clone()))
        .collect();
    for (rev, step) in origins.into_iter().zip(&mut steps) {
        if let Some(deps) = step["dependencies"].as_array_mut() {
            for dep in deps {
                if let Some(id) = dep.as_str().and_then(|id| ids.get(&(rev, id.to_owned()))) {
                    *dep = id.clone();
                }
            }
        }
    }
    let (history, more) = changes(db, task, &aliases, &ids, &mut steps, before)?;
    let mut plan = Value::Null;
    plan["tasks"] = Value::Array(steps);
    let mut preview = worker_plan(&plan, revision);
    if !preview.is_null() {
        preview["version"] = json!(version);
        preview["historyMore"] = json!(more);
        if more {
            preview["historyCursor"] = history[history.len() - 1]["id"].clone();
        }
        preview["history"] = Value::Array(history);
    }
    Ok(preview)
}

fn changes(
    db: &Connection,
    task: &str,
    aliases: &HashMap<Key, usize>,
    ids: &HashMap<Key, Value>,
    steps: &mut [Value],
    before: Option<i64>,
) -> CoreResult<(Vec<Value>, bool)> {
    let mut statement = db.prepare(
        "SELECT type,json_object('revision',json_extract(payload_json,'$.revision'),
            'nodes',json_extract(payload_json,'$.nodes'),'reason',coalesce(json_extract(payload_json,'$.reason'),
               json_extract(payload_json,'$.proposal.reason')),
            'fixes',json_extract(payload_json,'$.fixes'),'finding_routes',json_extract(payload_json,'$.finding_routes'),
            'review',json_extract(payload_json,'$.review'),'rerun',json_extract(payload_json,'$.rerun'),
            'node',json_extract(payload_json,'$.node'),'followup_node',json_extract(payload_json,'$.followup_node')),id
        FROM runtime_events
        WHERE task_id=? AND actor='runtime' AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED',
        'REVIEW_CHANGES_REQUESTED','OUTCOME_EVIDENCE_INVALIDATED','REVIEW_RERUN','REPLAN_REQUEST_ACCEPTED')
        ORDER BY id")?;
    let mut rows = statement.query([task])?;
    // Link all completed steps independent of the requested page. Retain at most
    // one page of changes in memory, newest first.
    let mut history = VecDeque::with_capacity(HISTORY_PAGE);
    let mut more = false;
    let mut request = None;
    let mut followups = HashSet::new();
    let mut previous_plan = None;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(2)?;
        let kind: String = row.get(0)?;
        let event: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let Some(rev) = event["revision"].as_i64() else {
            continue;
        };
        if kind == "REPLAN_REQUEST_ACCEPTED" {
            request = event["reason"]
                .as_str()
                .map(|reason| (rev, reason.to_owned()));
            continue;
        }
        let mut added = Vec::<Value>::new();
        let mut removed = Vec::new();
        let mut source_plan = None;
        let mut reason = event["reason"].as_str().unwrap_or_default().to_owned();
        let mut connect = |next: &str, source: Option<&Value>, why: &str| {
            let Some(&index) = aliases.get(&(rev, next.to_owned())) else {
                return;
            };
            let step = &mut steps[index];
            if !added.contains(&step["id"]) {
                added.push(step["id"].clone());
            }
            if !why.is_empty() {
                step["reason"] = json!(why);
            }
            if let Some(id) = source.filter(|id| **id != step["id"]) {
                if step["repairOf"].is_null() {
                    step["repairOf"] = json!([]);
                }
                if let Some(list) = step["repairOf"].as_array_mut() {
                    if !list.contains(id) {
                        list.push(id.clone());
                    }
                }
            }
        };
        match kind.as_str() {
            "PLAN_ACCEPTED" | "PLAN_AMENDED" => {
                let expected = if kind == "PLAN_ACCEPTED" {
                    rev - 1
                } else {
                    rev
                };
                source_plan = previous_plan
                    .replace((rev, id))
                    .filter(|(prior, _)| *prior == expected)
                    .map(|(_, event)| event);
                if kind == "PLAN_ACCEPTED" {
                    if let Some((_, why)) = request.take().filter(|(r, _)| *r == rev - 1) {
                        reason = why;
                    }
                }
                let nodes = &event["nodes"];
                for field in ["cancelled", "changed"] {
                    removed.extend(nodes[field].as_array().into_iter().flatten().cloned());
                }
                for field in ["added", "changed"] {
                    for id in nodes[field]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        if field == "added" && followups.remove(&(rev, id.to_owned())) {
                            continue;
                        }
                        connect(id, None, &reason);
                    }
                }
                for item in nodes["continued"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(old)) =
                        (item["node"].as_str(), item["source_revision"].as_i64())
                    {
                        let why = match item["reason"].as_str() {
                            Some("execution_inputs_changed") => {
                                "Files in this step’s scope changed."
                            }
                            Some("assignment_changed") => "The assignment changed.",
                            Some("unfinished_execution") => "The previous attempt did not finish.",
                            Some("execution_evidence_unbound") => {
                                "Earlier evidence could not be tied to this assignment."
                            }
                            Some("current_assignment_required") => {
                                "This step needs a fresh result."
                            }
                            Some("dependency_changed") => "A dependency changed.",
                            _ => "Work continued.",
                        }
                        .to_owned();
                        connect(id, ids.get(&(old, id.to_owned())), &why);
                        if reason.is_empty() {
                            reason = why;
                        }
                    }
                }
                if reason.is_empty() {
                    reason = "Pending work updated".into();
                }
            }
            "REVIEW_CHANGES_REQUESTED" => {
                reason = "Review requested changes".into();
                for fix in event["fixes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    connect(fix, None, &reason);
                }
                for route in event["finding_routes"].as_array().into_iter().flatten() {
                    let source = route["source_node"]
                        .as_str()
                        .and_then(|id| ids.get(&(rev, id.to_owned())));
                    for fix in route["repair_nodes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        connect(fix, source, &reason);
                    }
                }
            }
            _ => {
                let (from, to) = if kind == "REVIEW_RERUN" {
                    ("review", "rerun")
                } else {
                    ("node", "followup_node")
                };
                if let Some(id) = event[to].as_str() {
                    if kind == "OUTCOME_EVIDENCE_INVALIDATED" {
                        followups.insert((rev, id.to_owned()));
                    }
                    connect(
                        id,
                        event[from]
                            .as_str()
                            .and_then(|id| ids.get(&(rev, id.to_owned()))),
                        &reason,
                    );
                }
            }
        }
        if before.is_none_or(|cursor| id < cursor) && (!added.is_empty() || !removed.is_empty()) {
            if history.len() == HISTORY_PAGE {
                history.pop_back();
                more = true;
            }
            history.push_front((
                json!({"id":id,"reason":reason,"added":added,"removed":removed}),
                source_plan,
            ));
        }
    }
    // Resolve only the page being returned. The replacement may reuse an id
    // with a new objective, and the original runtime row can already be gone.
    let mut titles = db.prepare(
        "SELECT json_extract(node.value,'$.id'),substr(json_extract(node.value,'$.objective'),1,161)
         FROM runtime_events e, json_each(e.payload_json,'$.plan.tasks') node
         WHERE e.id=? AND e.task_id=? AND e.actor='runtime' AND e.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
           AND node.type='object' AND json_type(node.value,'$.id')='text'
         GROUP BY json_extract(node.value,'$.id')
         HAVING count(*)=1 AND json_type(node.value,'$.objective')='text'
         LIMIT ?",
    )?;
    let mut page = Vec::with_capacity(history.len());
    for (mut change, source) in history {
        let removed = change["removed"].as_array_mut().unwrap();
        if let Some(event) = source.filter(|_| !removed.is_empty()) {
            let mut rows = titles.query((event, task, cortex_core::lifecycle::MAX_NODES as i64))?;
            let mut labels = HashMap::new();
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let objective: String = row.get(1)?;
                if !objective.trim().is_empty() {
                    let mut title = objective.chars().take(160).collect::<String>();
                    if title.len() < objective.len() {
                        title.push('…');
                    }
                    labels.insert(id, title);
                }
            }
            for label in removed {
                if let Some(title) = label.as_str().and_then(|id| labels.get(id)) {
                    *label = json!(title);
                }
            }
        }
        page.push(change);
    }
    Ok((page, more))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuous_plan_history_uses_the_title_before_each_change() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(r#"CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id,type,actor,payload_json);
            INSERT INTO runtime_events VALUES
            (1,'t','PLAN_ACCEPTED','runtime','{"revision":1,"plan":{"tasks":[{"id":"build","objective":"Build the desktop app"}]}}'),
            (2,'t','PLAN_AMENDED','runtime','{"revision":1,"nodes":{"changed":["build"]},"plan":{"tasks":[{"id":"build","objective":"Build the Android app"}]}}'),
            (3,'other','PLAN_AMENDED','runtime','{"revision":1,"plan":{"tasks":[{"id":"build","objective":"Private work"}]}}'),
            (4,'t','PLAN_ACCEPTED','runtime','{"revision":2,"nodes":{"cancelled":["build","legacy"]},"plan":{"tasks":[]}}');"#).unwrap();
        let (page, more) =
            changes(&db, "t", &HashMap::new(), &HashMap::new(), &mut [], None).unwrap();
        assert!(!more);
        assert_eq!(
            page[0]["removed"],
            json!(["Build the Android app", "legacy"])
        );
        assert_eq!(page[1]["removed"], json!(["Build the desktop app"]));
    }

    #[test]
    fn continuous_plan_keeps_each_report_once_and_links_corrections() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(r#"CREATE TABLE runtime_tasks(task_id,revision,plan_json);
          CREATE TABLE runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref,result_json);
          CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id,type,actor,payload_json);
          INSERT INTO runtime_tasks VALUES('t',2,'{"tasks":[{"id":"a"},{"id":"b"}]}');
          INSERT INTO runtime_nodes VALUES
          ('t',1,'a','worker-general','Prepare','[]','[]','execution','completed','first','{"report_ref":"original"}'),
          ('t',1,'b','worker-general','Build','["a"]','[]','execution','completed','second','{"report_ref":"build"}'),
          ('t',1,'gone','worker-general','Removed','[]','[]','execution','pending',NULL,NULL),
          ('t',2,'a','worker-general','Prepare','[]','[]','execution','completed',NULL,'{"report_ref":"original"}'),
          ('t',2,'b','worker-general','Correct','["a"]','[]','execution','completed','third','{"report_ref":"corrected"}'),
          ('t',2,'review','worker-code-reviewer','Review','["b"]','[]','review','completed','fourth','{"report_ref":"review-report"}'),
          ('t',2,'repair','worker-general','Fix','["review"]','[]','execution','pending',NULL,NULL),
          ('other',1,'outside','worker-general','Private','[]','[]','execution','completed','fifth','{"report_ref":"private"}');
          INSERT INTO runtime_events VALUES
          (1,'t','PLAN_ACCEPTED','runtime','{"revision":2,"nodes":{"cancelled":["gone"],"continued":[{"node":"b","source_revision":1,"reason":"assignment_changed"}]}}'),
          (2,'t','REVIEW_CHANGES_REQUESTED','runtime','{"revision":2,"fixes":["repair"],"finding_routes":[{"source_node":"b","repair_nodes":["repair"]}]}');"#).unwrap();
        let raw: String = db
            .query_row("SELECT plan_json FROM runtime_tasks", [], |row| row.get(0))
            .unwrap();
        let detail = read(&db, "t", 2, None, Some(&raw), false, None).unwrap();
        let summary = read(&db, "t", 2, None, None, true, None).unwrap();
        assert_eq!(
            summary,
            json!({"revision":2,"version":2,"done":4,"total":5})
        );
        let steps = detail["nodes"].as_array().unwrap();
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[0]["workerId"], "first");
        assert_eq!(steps[0]["reportId"], "original");
        assert_eq!(steps[1]["reportId"], "build");
        assert_ne!(steps[1]["id"], steps[2]["id"]);
        assert_eq!(steps[2]["repairOf"][0], steps[1]["id"]);
        assert_eq!(steps[3]["stage"], "review");
        assert_eq!(steps[4]["repairOf"], json!(["b"]));
        assert_eq!(detail["history"][0]["added"], json!(["repair"]));
        assert_eq!(detail["history"][1]["removed"], json!(["gone"]));
        let reopened = read(&db, "t", 2, Some(2), None, true, None).unwrap();
        assert_eq!(reopened["total"], 4);
        db.execute_batch(r#"INSERT INTO runtime_events VALUES
          (3,'t','REVIEW_EVIDENCE_RETURNED','runtime','{"revision":2,"node":"b","previous_assignment":"third","previous_status":"completed","previous_report":"corrected"}');
          UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL WHERE task_id='t' AND revision=2 AND node_id='b';"#).unwrap();
        let returned = read(&db, "t", 2, None, Some(&raw), false, None).unwrap();
        assert_eq!(returned["nodes"][2]["reportId"], "corrected");
        assert_eq!(
            returned["nodes"][3]["repairOf"][0],
            returned["nodes"][2]["id"]
        );
        assert_eq!(
            read(&db, "t", 2, None, None, true, None).unwrap(),
            json!({"revision":2,"version":3,"done":4,"total":6})
        );
        for _ in 0..HISTORY_PAGE {
            db.execute("INSERT INTO runtime_events(task_id,type,actor,payload_json) VALUES('t','PLAN_AMENDED','runtime',?)",
            [json!({"revision":2,"nodes":{"cancelled":["x"]}}).to_string()]).unwrap();
        }
        let newest = read(&db, "t", 2, None, Some(&raw), false, None).unwrap();
        assert_eq!(newest["historyMore"], true);
        assert_eq!(newest["historyCursor"], 4);
        let older = read(&db, "t", 2, None, Some(&raw), false, Some(4)).unwrap();
        assert_eq!(older["historyMore"], false);
        assert_eq!(older["history"], detail["history"]);
        assert_eq!(older["nodes"], newest["nodes"]);
        assert_eq!(older["version"], newest["version"]);

        db.execute_batch(r#"UPDATE runtime_nodes SET status='cancelled' WHERE node_id='b' AND revision=2;
          INSERT INTO runtime_nodes VALUES ('t',2,'check','worker-general','Check','["a"]','[]','execution','pending',NULL,NULL);
          INSERT INTO runtime_events(task_id,type,actor,payload_json) VALUES
          ('t','OUTCOME_EVIDENCE_INVALIDATED','runtime','{"revision":2,"node":"a","followup_node":"check","reason":"Input changed"}'),
          ('t','PLAN_AMENDED','runtime','{"revision":2,"nodes":{"added":["check"]}}');"#).unwrap();
        let changed = read(&db, "t", 2, None, Some(&raw), false, None).unwrap();
        assert_eq!(changed["history"][0]["reason"], "Input changed");
        assert_eq!(changed["history"][1]["removed"], json!(["x"]));
        assert_eq!(changed["nodes"][5]["repairOf"], json!(["a"]));
        let compact = read(&db, "t", 2, None, None, true, None).unwrap();
        assert_eq!(compact["total"], 6);
        assert_eq!(changed["nodes"].as_array().unwrap().len(), 6);
    }
}
