//! Runtime-owned step size (node fusion): at plan acceptance, consecutive or
//! overlapping nodes of one role are fused into one coherent assignment so each
//! worker session does not re-read the capsule and reports for a tiny step.
//!
//! The fusion is deterministic and conservative. Nodes stay separate when their
//! role, competencies, access class or routing differ, when the coordinator
//! marked one `isolate`, when they carry required reads, visual evidence or a
//! test-first marker, when their typed outputs collide, when the fusion would
//! create a cycle, when either step looks long-running (an external wait) or
//! the result would exceed the size bounds below. The caller never fuses an
//! answer plan, a sprint planning task or a sprint member with a declared
//! contract. Original node ids stay mapped: the record names each original
//! step with the outcomes it delivered, and the fused assignment's brief lists
//! the steps (`fused_from`), so reports, review and verification stay per
//! outcome.
use crate::{scheduler::policy, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Event recording which node ids were fused into which.
pub const FUSED: &str = "PLAN_NODES_FUSED";
/// Original plan nodes one merged node may stand for.
pub const MAX_ORIGINALS: usize = 3;
/// Declared paths one merged node may carry.
pub const MAX_SCOPE_PATHS: usize = 8;
/// Combined size of the raw step objectives a fused node may carry. Larger
/// steps are not small and keep their own worker.
const MAX_OBJECTIVE: usize = 3500;
const SEPARATOR: &str = "\n\n";
/// Phrases of an objective that waits on something outside the worker (a CI
/// run, a deployment, a soak): such a step is long-running and never fused.
const LONG_WAIT: [&str; 10] = [
    "wait for",
    "waiting for",
    "poll ",
    "polling",
    "soak",
    "overnight",
    "until ci",
    "ci run",
    "pipeline to",
    "deployment to",
];
const ROUTING: [&str; 5] = ["role", "work_kind", "provider", "model", "read_only"];

fn strings(node: &Value, key: &str) -> Vec<String> {
    node[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn present(node: &Value, key: &str) -> bool {
    node.get(key).is_some_and(|v| {
        !v.is_null() && v.as_array().is_none_or(|items| !items.is_empty()) && *v != false
    })
}

fn mergeable(node: &Value) -> bool {
    node["id"].as_str().is_some_and(|id| !id.starts_with('_'))
        && !present(node, "required_reports")
        && !present(node, "required_tools")
        && !present(node, "visual_evidence")
        && !present(node, "test_first_baseline")
        && !present(node, "isolate")
        && !long_running(node)
}

fn long_running(node: &Value) -> bool {
    let text = node["objective"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    LONG_WAIT.iter().any(|phrase| text.contains(phrase))
}

/// `complexity` omitted, null or `normal` route alike.
fn complexity(node: &Value) -> &str {
    node["complexity"].as_str().unwrap_or("normal")
}

fn competency_set(node: &Value) -> BTreeSet<String> {
    strings(node, "competencies").into_iter().collect()
}

fn specific_overlap(a: &Value, b: &Value) -> bool {
    let specific = |s: &String| s != "." && !s.is_empty();
    let right = strings(b, "scope");
    strings(a, "scope").iter().filter(|s| specific(s)).any(|l| {
        right
            .iter()
            .filter(|s| specific(s))
            .any(|r| policy::overlaps(l, r))
    })
}

/// True when `to` is reachable from `from` over dependency edges, skipping the
/// direct edge between the two merge candidates.
fn reaches(nodes: &[Value], from: &str, to: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut open = vec![from.to_owned()];
    while let Some(current) = open.pop() {
        for node in nodes {
            let id = node["id"].as_str().unwrap_or_default();
            if !strings(node, "dependencies").contains(&current) {
                continue;
            }
            if id == to && current != from {
                return true;
            }
            if id == to {
                continue;
            }
            if seen.insert(id.to_owned()) {
                open.push(id.to_owned());
            }
        }
    }
    false
}

fn union(a: &Value, b: &Value, key: &str, limit: usize) -> Option<Vec<String>> {
    let mut out = strings(a, key);
    for item in strings(b, key) {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    (out.len() <= limit).then_some(out)
}

fn compatible(nodes: &[Value], i: usize, j: usize, originals: &[usize]) -> Option<Value> {
    let (a, b) = (&nodes[i], &nodes[j]);
    if !mergeable(a) || !mergeable(b) || originals[i] + originals[j] > MAX_ORIGINALS {
        return None;
    }
    if ROUTING.iter().any(|k| a.get(*k) != b.get(*k))
        || complexity(a) != complexity(b)
        || competency_set(a) != competency_set(b)
    {
        return None;
    }
    // Outcomes stay separable (owner scope reduction, review and completion are
    // per outcome): merge only nodes delivering the same outcomes, or none.
    let outcomes = |n: &Value| strings(n, "delivers").into_iter().collect::<BTreeSet<_>>();
    let (oa, ob) = (outcomes(a), outcomes(b));
    if !oa.is_empty() && !ob.is_empty() && oa != ob {
        return None;
    }
    let (ida, idb) = (a["id"].as_str()?, b["id"].as_str()?);
    // A consumer requiring both reports needs two distinct producers, even
    // when it asks for different sections of their reports.
    if nodes.iter().any(|node| {
        let reports = node["required_reports"].as_array();
        [ida, idb].iter().all(|id| {
            reports.is_some_and(|entries| entries.iter().any(|entry| entry["from_node"] == *id))
        })
    }) {
        return None;
    }
    let a_feeds_b = strings(b, "dependencies").contains(&ida.to_owned());
    let b_feeds_a = strings(a, "dependencies").contains(&idb.to_owned());
    if a_feeds_b && b_feeds_a {
        return None;
    }
    // A merge must not create a cycle: no other path may connect the two.
    if reaches(nodes, ida, idb) || reaches(nodes, idb, ida) {
        return None;
    }
    let consumers = |id: &str| {
        nodes
            .iter()
            .filter(|n| strings(n, "dependencies").iter().any(|d| d == id))
            .count()
    };
    let strict_chain = (a_feeds_b && strings(b, "dependencies").len() == 1 && consumers(ida) == 1)
        || (b_feeds_a && strings(a, "dependencies").len() == 1 && consumers(idb) == 1);
    if !(specific_overlap(a, b) || strict_chain) {
        return None;
    }
    // Upstream first, otherwise plan order.
    let (first, second) = if b_feeds_a { (b, a) } else { (a, b) };
    let scope = union(first, second, "scope", MAX_SCOPE_PATHS)?;
    let delivers = union(first, second, "delivers", 32)?;
    let competencies = union(first, second, "competencies", 4)?;
    let outputs_a = first["typed_outputs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut outputs = outputs_a.clone();
    for output in second["typed_outputs"].as_array().into_iter().flatten() {
        if outputs_a.contains(output) {
            return None;
        }
        outputs.push(output.clone());
    }
    if outputs.len() > 16 {
        return None;
    }
    let context = crate::plan_context::union(&first["context"], &second["context"])?;
    let objective = format!(
        "{}{SEPARATOR}{}",
        first["objective"].as_str()?,
        second["objective"].as_str()?
    );
    if objective.chars().count() > MAX_OBJECTIVE {
        return None;
    }
    let ids = [ida, idb];
    let mut dependencies = Vec::new();
    for d in strings(first, "dependencies")
        .into_iter()
        .chain(strings(second, "dependencies"))
    {
        if !ids.contains(&d.as_str()) && !dependencies.contains(&d) {
            dependencies.push(d);
        }
    }
    let mut merged = first.clone();
    merged["id"] = json!(ida);
    merged["objective"] = json!(objective);
    merged["scope"] = json!(scope);
    merged["dependencies"] = json!(dependencies);
    merged["competencies"] = json!(competencies);
    if competencies.is_empty() {
        if merged.get("base_sufficiency_reason").is_none() {
            merged["base_sufficiency_reason"] = second["base_sufficiency_reason"].clone();
        }
    } else if let Some(map) = merged.as_object_mut() {
        map.remove("base_sufficiency_reason");
    }
    match context {
        Some(context) => merged["context"] = context,
        None => {
            if let Some(map) = merged.as_object_mut() {
                map.remove("context");
            }
        }
    }
    if delivers.is_empty() {
        if let Some(map) = merged.as_object_mut() {
            map.remove("delivers");
        }
    } else {
        merged["delivers"] = json!(delivers);
    }
    if outputs.is_empty() {
        if let Some(map) = merged.as_object_mut() {
            map.remove("typed_outputs");
        }
    } else {
        merged["typed_outputs"] = json!(outputs);
    }
    Some(merged)
}

/// Merge nodes of `plan` in place and return the merge records. Node ids in
/// `keep` (nodes of the plan in force) are never merged, so retained work and
/// its evidence stay bound to the same node. Returns no record for a plan
/// that is left unchanged.
pub fn normalize(plan: &mut Value, keep: &BTreeSet<String>) -> Vec<Value> {
    if plan.get("typed_output_bindings").is_some() {
        return Vec::new();
    }
    let Some(mut nodes) = plan["tasks"].as_array().cloned() else {
        return Vec::new();
    };
    let originals_by_id: BTreeMap<String, Value> = nodes
        .iter()
        .filter_map(|n| Some((n["id"].as_str()?.to_owned(), n.clone())))
        .collect();
    let mut originals: Vec<usize> = vec![1; nodes.len()];
    let mut members: Vec<Vec<String>> = nodes
        .iter()
        .map(|n| vec![n["id"].as_str().unwrap_or_default().to_owned()])
        .collect();
    'again: loop {
        for i in 0..nodes.len() {
            for j in i + 1..nodes.len() {
                let protected = |n: &Value| n["id"].as_str().is_some_and(|id| keep.contains(id));
                if protected(&nodes[i]) || protected(&nodes[j]) {
                    continue;
                }
                let Some(merged) = compatible(&nodes, i, j, &originals) else {
                    continue;
                };
                // The survivor keeps the upstream node's id; rewrite the other.
                let survivor = merged["id"].as_str().unwrap_or_default().to_owned();
                let gone = [&nodes[i], &nodes[j]]
                    .iter()
                    .filter_map(|n| n["id"].as_str())
                    .find(|id| *id != survivor)
                    .unwrap_or_default()
                    .to_owned();
                let (keep_index, drop_index) = if nodes[i]["id"] == survivor {
                    (i, j)
                } else {
                    (j, i)
                };
                let moved = std::mem::take(&mut members[drop_index]);
                originals[keep_index] += originals[drop_index];
                let upstream_dropped = strings(&nodes[keep_index], "dependencies").contains(&gone);
                if upstream_dropped {
                    members[keep_index] =
                        [moved, std::mem::take(&mut members[keep_index])].concat();
                } else {
                    members[keep_index].extend(moved);
                }
                nodes[keep_index] = merged;
                nodes.remove(drop_index);
                originals.remove(drop_index);
                members.remove(drop_index);
                for node in &mut nodes {
                    rewrite(node, &gone, &survivor);
                }
                continue 'again;
            }
        }
        break;
    }
    let mut records = Vec::new();
    for (node, ids) in nodes.iter_mut().zip(&members) {
        if ids.len() < 2 {
            continue;
        }
        let steps: Vec<Value> = ids
            .iter()
            .map(|id| {
                let original = &originals_by_id[id];
                json!({"node":id,"delivers":original["delivers"]})
            })
            .collect();
        node["objective"] = json!(fused_objective(ids, &originals_by_id));
        records.push(json!({"node":node["id"],"merged_from":ids,"steps":steps,
            "scope":node["scope"],"delivers":node["delivers"],
            "typed_outputs":node["typed_outputs"]}));
    }
    if !records.is_empty() {
        plan["tasks"] = json!(nodes);
    }
    records
}

/// The fused objective lists the original steps in order, each under its
/// original node id, so the worker reports (and review judges) per step.
fn fused_objective(ids: &[String], originals: &BTreeMap<String, Value>) -> String {
    let mut out = format!(
        "This assignment fuses {} consecutive plan steps. Do them in this one session, in order, and finish each step's own check before starting the next.",
        ids.len()
    );
    for (index, id) in ids.iter().enumerate() {
        out.push_str(&format!(
            "\n\nStep {} (plan node {id}): {}",
            index + 1,
            originals[id]["objective"].as_str().unwrap_or_default()
        ));
    }
    out.push_str(&format!(
        "\n\nIn your report keep each step's result and checks under its plan node id ({}), so every step stays separately reviewable.",
        ids.join(", ")
    ));
    out
}

/// The original plan node ids a fused node of the plan in force stands for
/// (upstream first), read from the `PLAN_ACCEPTED` receipt. `None` when the
/// node was not fused.
pub fn fused_from(db: &Connection, task: &str, node: &str) -> CoreResult<Option<Vec<String>>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='PLAN_ACCEPTED'
             ORDER BY id DESC LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let accepted: Value = serde_json::from_str(&raw)?;
    Ok(accepted["fused_nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|record| record["node"] == node)
        .map(|record| strings(record, "merged_from")))
}

fn rewrite(node: &mut Value, from: &str, to: &str) {
    if let Some(dependencies) = node["dependencies"].as_array() {
        let mut out: Vec<Value> = Vec::new();
        for d in dependencies {
            let d = if d == from { json!(to) } else { d.clone() };
            if !out.contains(&d) {
                out.push(d);
            }
        }
        node["dependencies"] = json!(out);
    }
    if node["id"] == to {
        return;
    }
    for entry in node["required_reports"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        if entry["from_node"] == from {
            entry["from_node"] = json!(to);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, role: &str, scope: &[&str], deps: &[&str]) -> Value {
        json!({"id":id,"role":role,"objective":format!("do {id}"),"scope":scope,
            "dependencies":deps,"model":"auto","competencies":["testing"]})
    }
    fn ids(plan: &Value) -> Vec<String> {
        plan["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap().to_owned())
            .collect()
    }
    fn run(tasks: Vec<Value>) -> (Value, Vec<Value>) {
        let mut plan = json!({"tasks":tasks,"verification":[["true"]]});
        let records = normalize(&mut plan, &BTreeSet::new());
        (plan, records)
    }

    #[test]
    fn chain_of_same_role_same_file_nodes_merges_within_bound() {
        let (plan, records) = run(vec![
            node("a", "worker-general", &["src/x.rs"], &[]),
            node("b", "worker-general", &["src/x.rs"], &["a"]),
            node("c", "worker-general", &["src/x.rs"], &["b"]),
            node("d", "worker-general", &["src/x.rs"], &["c"]),
        ]);
        // At most three originals per node: a+b+c merge, d follows.
        assert_eq!(ids(&plan), ["a", "d"]);
        assert_eq!(plan["tasks"][1]["dependencies"], json!(["a"]));
        assert_eq!(records[0]["merged_from"], json!(["a", "b", "c"]));
    }

    #[test]
    fn independent_nodes_stay_parallel() {
        let (plan, records) = run(vec![
            node("a", "worker-general", &["src/a.rs"], &[]),
            node("b", "worker-general", &["src/b.rs"], &[]),
            node("root", "worker-general", &["."], &[]),
        ]);
        assert_eq!(ids(&plan), ["a", "b", "root"]);
        assert!(records.is_empty());
    }

    #[test]
    fn different_roles_or_access_never_merge() {
        let mut ro = node("b", "worker-general", &["src/x.rs"], &["a"]);
        ro["read_only"] = json!(true);
        let (plan, _) = run(vec![
            node("a", "worker-general", &["src/x.rs"], &[]),
            node("c", "worker-qa-engineer", &["src/x.rs"], &["a"]),
            ro,
        ]);
        assert_eq!(ids(&plan).len(), 3);
    }

    #[test]
    fn typed_outputs_dependencies_and_delivers_are_preserved() {
        let out = json!({"name":"report","version":"1","kind":"json"});
        let mut a = node("a", "worker-general", &["src/x.rs"], &["pre"]);
        a["delivers"] = json!(["one"]);
        a["typed_outputs"] = json!([out]);
        let mut b = node("b", "worker-general", &["src/y.rs"], &["a"]);
        b["delivers"] = json!(["one"]);
        let c = node("c", "worker-qa-engineer", &["src/y.rs"], &["b"]);
        let (plan, _) = run(vec![
            node("pre", "worker-architect", &["docs"], &[]),
            a,
            b,
            c,
        ]);
        assert_eq!(ids(&plan), ["pre", "a", "c"]);
        let a = &plan["tasks"][1];
        assert_eq!(a["scope"], json!(["src/x.rs", "src/y.rs"]));
        assert_eq!(a["delivers"], json!(["one"]));
        assert_eq!(a["typed_outputs"], json!([out]));
        assert_eq!(a["dependencies"], json!(["pre"]));
        assert_eq!(plan["tasks"][2]["dependencies"], json!(["a"]));
    }

    #[test]
    fn nodes_delivering_different_outcomes_stay_separate() {
        let mut a = node("a", "worker-general", &["src/x.rs"], &[]);
        a["delivers"] = json!(["one"]);
        let mut b = node("b", "worker-general", &["src/x.rs"], &["a"]);
        b["delivers"] = json!(["two"]);
        let (plan, records) = run(vec![a, b]);
        assert_eq!(ids(&plan).len(), 2);
        assert!(records.is_empty());
    }

    #[test]
    fn fan_out_chain_and_cycle_risk_stay_separate() {
        // b feeds both c and d: no strict chain, disjoint paths.
        let (plan, _) = run(vec![
            node("b", "worker-general", &["src/b.rs"], &[]),
            node("c", "worker-general", &["src/c.rs"], &["b"]),
            node("d", "worker-general", &["src/d.rs"], &["b"]),
        ]);
        assert_eq!(ids(&plan).len(), 3);
        // a -> m -> b with overlapping a and b would create a cycle.
        let (plan, _) = run(vec![
            node("a", "worker-general", &["src/x.rs"], &[]),
            node("m", "worker-qa-engineer", &["src/m.rs"], &["a"]),
            node("b", "worker-general", &["src/x.rs"], &["m"]),
        ]);
        assert_eq!(ids(&plan).len(), 3);
    }

    #[test]
    fn plan_in_force_and_guarded_nodes_are_kept() {
        let mut plan = json!({"tasks":[
            node("a", "worker-general", &["src/x.rs"], &[]),
            node("b", "worker-general", &["src/x.rs"], &["a"])],"verification":[["true"]]});
        let keep = BTreeSet::from(["a".to_owned()]);
        assert!(normalize(&mut plan, &keep).is_empty());
        let mut guarded = node("b", "worker-general", &["src/x.rs"], &["a"]);
        guarded["required_reports"] = json!([{"from_node":"a"}]);
        let (plan, _) = run(vec![
            node("a", "worker-general", &["src/x.rs"], &[]),
            guarded,
        ]);
        assert_eq!(ids(&plan).len(), 2);
    }

    #[test]
    fn fusion_preserves_distinct_required_report_producers() {
        let mut consumer = node("read", "worker-general", &["src/y.rs"], &["a", "b"]);
        consumer["required_reports"] = json!([{"from_node":"a"},{"from_node":"b"}]);
        let (plan, records) = run(vec![
            node("a", "worker-general", &["src/x.rs"], &[]),
            node("b", "worker-general", &["src/x.rs"], &[]),
            consumer.clone(),
        ]);
        assert!(records.is_empty());
        assert_eq!(plan["tasks"][2], consumer);
        crate::required_reports::validate(&plan["tasks"][2], 2).unwrap();
    }

    #[test]
    fn merged_nodes_union_their_contexts_within_bounds() {
        let mut a = node("a", "worker-general", &["src/x.rs"], &[]);
        a["context"] = json!({"files":[{"path":"src/x.rs","lines":"10-20","why":"entry"}],
            "facts":["one","shared"],"avoid":["docs"]});
        let mut b = node("b", "worker-general", &["src/x.rs"], &["a"]);
        b["context"] = json!({"facts":["shared","two"],"decisions":["keep the API"]});
        let (plan, records) = run(vec![a.clone(), b]);
        assert_eq!(ids(&plan), ["a"]);
        assert_eq!(records.len(), 1);
        let context = &plan["tasks"][0]["context"];
        assert_eq!(context["facts"], json!(["one", "shared", "two"]));
        assert_eq!(context["decisions"], json!(["keep the API"]));
        assert_eq!(context["files"][0]["path"], "src/x.rs");
        // A union beyond a bound keeps the nodes apart instead of dropping context.
        let mut c = node("c", "worker-general", &["src/x.rs"], &["a"]);
        c["context"] = json!({"facts":(0..crate::plan_context::MAX_FACTS).map(|n| format!("f{n}")).collect::<Vec<_>>()});
        let (plan, records) = run(vec![a, c]);
        assert_eq!(ids(&plan).len(), 2);
        assert!(records.is_empty());
    }

    fn pair(second: impl FnOnce(&mut Value)) -> usize {
        let mut b = node("b", "worker-general", &["src/x.rs"], &["a"]);
        second(&mut b);
        let (plan, _) = run(vec![node("a", "worker-general", &["src/x.rs"], &[]), b]);
        ids(&plan).len()
    }

    #[test]
    fn isolate_long_waits_and_differing_competencies_keep_nodes_apart() {
        assert_eq!(pair(|_| {}), 1);
        assert_eq!(pair(|b| b["isolate"] = json!(true)), 2);
        // isolate=false is the same as omitted.
        assert_eq!(pair(|b| b["isolate"] = json!(false)), 1);
        assert_eq!(
            pair(|b| b["objective"] = json!("Wait for the CI run to finish and read it")),
            2
        );
        assert_eq!(pair(|b| b["competencies"] = json!(["security"])), 2);
        assert_eq!(pair(|b| b["complexity"] = json!("high")), 2);
        // normal and omitted complexity route alike.
        assert_eq!(pair(|b| b["complexity"] = json!("normal")), 1);
    }

    #[test]
    fn large_steps_are_not_small_enough_to_fuse() {
        assert_eq!(
            pair(|b| b["objective"] = json!("x".repeat(MAX_OBJECTIVE))),
            2
        );
    }

    #[test]
    fn fused_objective_lists_ordered_steps_and_outcomes_map_to_original_ids() {
        let mut a = node("pin", "worker-general", &["src/x.rs"], &[]);
        a["delivers"] = json!(["pinned"]);
        a["objective"] = json!("Pin the updated PR");
        let mut b = node("bind", "worker-general", &["src/y.rs"], &["pin"]);
        b["delivers"] = json!(["pinned"]);
        b["objective"] = json!("Bind the candidate verification");
        let (plan, records) = run(vec![a, b]);
        assert_eq!(ids(&plan), ["pin"]);
        let objective = plan["tasks"][0]["objective"].as_str().unwrap();
        let first = objective
            .find("Step 1 (plan node pin): Pin the updated PR")
            .unwrap();
        let second = objective
            .find("Step 2 (plan node bind): Bind the candidate verification")
            .unwrap();
        assert!(first < second);
        assert!(objective.contains("(pin, bind)"));
        assert_eq!(records[0]["merged_from"], json!(["pin", "bind"]));
        assert_eq!(
            records[0]["steps"],
            json!([{"node":"pin","delivers":["pinned"]},{"node":"bind","delivers":["pinned"]}])
        );
        assert_eq!(plan["tasks"][0]["delivers"], json!(["pinned"]));
    }
}
