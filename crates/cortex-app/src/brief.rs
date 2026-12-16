//! Assignment brief (JSON delivered as the worker's first prompt). Pure.
use cortex_domain::{NodeId, PlanNode};
use serde_json::{json, Map, Value};

/// What a finished predecessor node left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Predecessor {
    pub node: String,
    pub role: String,
    pub summary: String,
    pub report_ids: Vec<String>,
}

pub struct BriefInput<'a> {
    pub assignment_ref: &'a NodeId,
    pub node: &'a PlanNode,
    /// `worker-<profile>`.
    pub profile: &'a str,
    /// `execution` | `review`.
    pub stage: &'a str,
    pub goal: &'a str,
    pub revision: u32,
    pub deliverable: Option<&'a str>,
    pub outcomes: Vec<String>,
    pub predecessors: Vec<Predecessor>,
    /// Report template name of the profile (`general`, `investigation`, ...).
    pub report_template: &'a str,
    /// Owner messages / answers relevant to the assignment.
    pub owner_notes: Vec<String>,
}

/// Lead keys come first so the worker reads context and predecessor results before the objective.
pub fn build_brief(i: &BriefInput) -> Value {
    let mut m = Map::new();
    m.insert(
        "coordinator_context".into(),
        json!({"task_goal": i.goal, "revision": i.revision, "deliverable": i.deliverable, "outcomes": i.outcomes}),
    );
    m.insert(
        "predecessor_digest".into(),
        Value::Array(
            i.predecessors
                .iter()
                .map(|p| json!({"node": p.node, "role": p.role, "summary": p.summary, "report_ids": p.report_ids}))
                .collect(),
        ),
    );
    m.insert("assignment_ref".into(), json!(i.assignment_ref.as_str()));
    m.insert("node".into(), json!(i.node.id()));
    m.insert("role".into(), json!(i.profile.trim_start_matches("worker-")));
    m.insert("stage".into(), json!(i.stage));
    m.insert("objective".into(), json!(i.node.objective()));
    m.insert("scope".into(), json!(i.node.scope().patterns()));
    m.insert("read_only".into(), json!(i.node.is_read_only()));
    m.insert(
        "competencies".into(),
        Value::Array(i.node.competencies().iter().map(|c| json!(c.as_str())).collect()),
    );
    m.insert("predecessor_reports".into(), Value::Array(i.predecessors.iter().flat_map(|p| p.report_ids.iter().map(|r| json!(r))).collect()));
    m.insert(
        "required_reports".into(),
        json!([{"template": i.report_template, "publish_before": "result_submit"}]),
    );
    if !i.owner_notes.is_empty() {
        m.insert("owner_notes".into(), json!(i.owner_notes));
    }
    Value::Object(m)
}

pub fn render_prompt(brief: &Value) -> String {
    brief.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node() -> PlanNode {
        serde_json::from_value(json!({"id":"impl","role":"general","objective":"Add x","scope":["src/**"],"competencies":["backend","testing"]})).unwrap()
    }
    fn input<'a>(id: &'a NodeId, n: &'a PlanNode) -> BriefInput<'a> {
        BriefInput {
            assignment_ref: id,
            node: n,
            profile: "worker-general",
            stage: "execution",
            goal: "Do the thing",
            revision: 1,
            deliverable: Some("a patch"),
            outcomes: vec!["o1: works".into()],
            predecessors: vec![Predecessor { node: "scout".into(), role: "explorer".into(), summary: "found it".into(), report_ids: vec!["r_1".into()] }],
            report_template: "general",
            owner_notes: vec![],
        }
    }

    #[test]
    fn brief_carries_assignment_identity_and_objective() {
        let (id, n) = (NodeId::from_plan("impl").unwrap(), node());
        let b = build_brief(&input(&id, &n));
        assert_eq!(b["assignment_ref"], "n_impl");
        assert_eq!(b["node"], "impl");
        assert_eq!(b["role"], "general");
        assert_eq!(b["stage"], "execution");
        assert_eq!(b["objective"], "Add x");
        assert_eq!(b["scope"], json!(["src/**"]));
        assert_eq!(b["competencies"], json!(["backend", "testing"]));
        assert_eq!(b["read_only"], false);
        assert_eq!(b["coordinator_context"]["task_goal"], "Do the thing");
        assert_eq!(b["required_reports"][0]["template"], "general");
        assert!(b.get("owner_notes").is_none());
    }

    #[test]
    fn predecessors_are_summarised_with_report_ids() {
        let (id, n) = (NodeId::from_plan("impl").unwrap(), node());
        let b = build_brief(&input(&id, &n));
        assert_eq!(b["predecessor_digest"][0]["summary"], "found it");
        assert_eq!(b["predecessor_digest"][0]["report_ids"], json!(["r_1"]));
        assert_eq!(b["predecessor_reports"], json!(["r_1"]));
    }

    #[test]
    fn context_and_digest_lead_the_rendered_prompt() {
        let (id, n) = (NodeId::from_plan("impl").unwrap(), node());
        let s = render_prompt(&build_brief(&input(&id, &n)));
        let (a, b, c) = (s.find("coordinator_context").unwrap(), s.find("predecessor_digest").unwrap(), s.find("assignment_ref").unwrap());
        assert!(a < b && b < c);
        assert!(serde_json::from_str::<Value>(&s).is_ok());
    }

    #[test]
    fn owner_notes_included_when_present() {
        let (id, n) = (NodeId::from_plan("impl").unwrap(), node());
        let mut i = input(&id, &n);
        i.owner_notes = vec!["use postgres".into()];
        assert_eq!(build_brief(&i)["owner_notes"], json!(["use postgres"]));
    }

    // ---- characterization tests (coverage audit)

    #[test]
    fn characterizes_read_only_review_brief_has_no_deliverable_and_its_role_name() {
        let n: PlanNode = serde_json::from_value(json!({"id":"rv","role":"explorer","objective":"Review it","scope":["src/**"],"read_only":true})).unwrap();
        let id = NodeId::from_plan("rv").unwrap();
        let mut i = input(&id, &n);
        i.profile = "worker-code-reviewer";
        i.stage = "review";
        i.deliverable = None;
        i.report_template = "review";
        let b = build_brief(&i);
        assert_eq!((b["role"].as_str(), b["stage"].as_str(), b["read_only"].as_bool()), (Some("code-reviewer"), Some("review"), Some(true)));
        assert!(b["coordinator_context"]["deliverable"].is_null());
        assert_eq!(b["required_reports"][0], json!({"template":"review","publish_before":"result_submit"}));
        assert_eq!(b["coordinator_context"]["outcomes"], json!(["o1: works"]));
        assert_eq!(b["coordinator_context"]["revision"], 1);
    }

    #[test]
    fn characterizes_predecessor_reports_flatten_in_digest_order() {
        let (id, n) = (NodeId::from_plan("impl").unwrap(), node());
        let mut i = input(&id, &n);
        i.predecessors = vec![
            Predecessor { node: "a".into(), role: "explorer".into(), summary: "sa".into(), report_ids: vec!["r_1".into(), "r_2".into()] },
            Predecessor { node: "b".into(), role: "general".into(), summary: "sb".into(), report_ids: vec![] },
            Predecessor { node: "c".into(), role: "general".into(), summary: "sc".into(), report_ids: vec!["r_3".into()] },
        ];
        let b = build_brief(&i);
        assert_eq!(b["predecessor_reports"], json!(["r_1", "r_2", "r_3"]));
        assert_eq!(b["predecessor_digest"].as_array().unwrap().len(), 3);
        assert_eq!(b["predecessor_digest"][1]["report_ids"], json!([]));
    }
}
