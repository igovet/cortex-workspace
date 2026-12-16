use super::scope::Scope;
use crate::kernel::DomainError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Explorer,
    General,
}
impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Explorer => "explorer",
            Role::General => "general",
        }
    }
}

macro_rules! competencies {
    ($($v:ident = $s:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum Competency { $(#[serde(rename = $s)] $v),* }
        impl Competency {
            pub const ALL: &'static [Competency] = &[$(Competency::$v),*];
            pub fn as_str(self) -> &'static str { match self { $(Competency::$v => $s),* } }
        }
    };
}
competencies!(
    Accessibility = "accessibility", Architecture = "architecture", Backend = "backend", Data = "data",
    Database = "database", Debugging = "debugging", Documentation = "documentation", Frontend = "frontend",
    Mobile = "mobile", Operations = "operations", Performance = "performance", Planning = "planning",
    Refactoring = "refactoring", Security = "security", Testing = "testing", Ux = "ux",
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Complexity {
    Low,
    #[default]
    Normal,
    High,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanOutcome {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Deserialize)]
struct RawPlanNode {
    id: String,
    role: String,
    objective: String,
    #[serde(default)]
    dependencies: Vec<String>,
    scope: Vec<String>,
    #[serde(default)]
    competencies: Vec<String>,
    model: Option<String>,
    complexity: Option<Complexity>,
    read_only: Option<bool>,
    #[serde(default)]
    priority: u32,
    work_kind: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// Default for `Plan::parallel_limit` when the plan does not set `max_parallel_workers`.
pub const DEFAULT_PARALLEL_WORKERS: usize = 3;

fn valid_plan_id(id: &str) -> bool {
    let mut c = id.chars();
    id.len() <= 64 && c.next().is_some_and(|f| f.is_ascii_alphabetic()) && c.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// One node of a plan. Invariants (checked on construction/deserialization): valid id,
/// role in {explorer, general}, non-empty objective, non-empty scope, known unique
/// competencies, no self dependency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawPlanNode")]
pub struct PlanNode {
    id: String,
    role: Role,
    objective: String,
    dependencies: Vec<String>,
    scope: Scope,
    competencies: Vec<Competency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    complexity: Option<Complexity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_only: Option<bool>,
    priority: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    work_kind: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl TryFrom<RawPlanNode> for PlanNode {
    type Error = DomainError;
    fn try_from(r: RawPlanNode) -> Result<Self, DomainError> {
        let mut issues = vec![];
        if !valid_plan_id(&r.id) {
            issues.push(format!("task id `{}` is invalid", r.id));
        }
        let role = match r.role.as_str() {
            "explorer" => Some(Role::Explorer),
            "general" => Some(Role::General),
            other => {
                issues.push(format!("task `{}`: invalid role `{other}`", r.id));
                None
            }
        };
        if r.objective.trim().is_empty() {
            issues.push(format!("task `{}`: empty objective", r.id));
        }
        let mut comps = vec![];
        for c in &r.competencies {
            match Competency::ALL.iter().find(|k| k.as_str() == c) {
                None => issues.push(format!("task `{}`: unknown competency `{c}`", r.id)),
                Some(k) if comps.contains(k) => issues.push(format!("task `{}`: duplicate competency `{c}`", r.id)),
                Some(k) => comps.push(*k),
            }
        }
        if r.dependencies.contains(&r.id) {
            issues.push(format!("task `{}` depends on itself", r.id));
        }
        let scope = Scope::new(r.scope).map_err(|_| issues.push(format!("task `{}`: scope must not be empty", r.id))).ok();
        match (role, scope, issues.is_empty()) {
            (Some(role), Some(scope), true) => Ok(PlanNode {
                id: r.id,
                role,
                objective: r.objective,
                dependencies: r.dependencies,
                scope,
                competencies: comps,
                model: r.model,
                complexity: r.complexity,
                read_only: r.read_only,
                priority: r.priority,
                work_kind: r.work_kind,
                extra: r.extra,
            }),
            _ => Err(DomainError::InvalidPlan(issues)),
        }
    }
}

impl PlanNode {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn role(&self) -> Role {
        self.role
    }
    pub fn objective(&self) -> &str {
        &self.objective
    }
    pub fn dependencies(&self) -> &[String] {
        &self.dependencies
    }
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn competencies(&self) -> &[Competency] {
        &self.competencies
    }
    /// `auto`, a tier name, `engine` or `engine/model`.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
    pub fn complexity(&self) -> Complexity {
        self.complexity.unwrap_or_default()
    }
    pub fn priority(&self) -> u32 {
        self.priority
    }
    pub fn work_kind(&self) -> Option<&str> {
        self.work_kind.as_deref()
    }
    pub fn extra(&self) -> &Map<String, Value> {
        &self.extra
    }
    /// Explorers are read-only unless stated otherwise; general nodes write unless `read_only`.
    pub fn is_read_only(&self) -> bool {
        self.read_only.unwrap_or(self.role == Role::Explorer)
    }
}

#[derive(Deserialize)]
struct RawPlan {
    #[serde(default)]
    outcomes: Vec<PlanOutcome>,
    #[serde(default)]
    tasks: Vec<Value>,
    #[serde(default)]
    verification: Vec<Vec<String>>,
    deliverable: Option<String>,
    max_parallel_workers: Option<u32>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// A valid plan: at least one task, unique ids, known dependencies, acyclic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawPlan")]
pub struct Plan {
    outcomes: Vec<PlanOutcome>,
    tasks: Vec<PlanNode>,
    verification: Vec<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deliverable: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_parallel_workers: Option<u32>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl TryFrom<RawPlan> for Plan {
    type Error = DomainError;
    fn try_from(r: RawPlan) -> Result<Self, DomainError> {
        let mut issues = vec![];
        let mut tasks = vec![];
        for v in r.tasks {
            match serde_json::from_value::<PlanNode>(v) {
                Ok(n) => tasks.push(n),
                Err(e) => issues.push(e.to_string().trim_start_matches("invalid plan: ").to_string()),
            }
        }
        if issues.is_empty() && tasks.is_empty() {
            issues.push("plan has no tasks".to_string());
        }
        let mut seen = HashSet::new();
        for t in &tasks {
            if !seen.insert(t.id.as_str()) {
                issues.push(format!("duplicate task id `{}`", t.id));
            }
        }
        for t in &tasks {
            for d in &t.dependencies {
                if d != &t.id && !seen.contains(d.as_str()) {
                    issues.push(format!("task `{}`: unknown dependency `{d}`", t.id));
                }
            }
        }
        if issues.is_empty() {
            if let Some(c) = find_cycle(&tasks) {
                issues.push(format!("dependency cycle: {}", c.join(" -> ")));
            }
        }
        if let Some(0) = r.max_parallel_workers {
            issues.push("max_parallel_workers must be >= 1".into());
        }
        if !issues.is_empty() {
            return Err(DomainError::InvalidPlan(issues));
        }
        Ok(Plan {
            outcomes: r.outcomes,
            tasks,
            verification: r.verification,
            deliverable: r.deliverable,
            max_parallel_workers: r.max_parallel_workers,
            extra: r.extra,
        })
    }
}

fn find_cycle(tasks: &[PlanNode]) -> Option<Vec<String>> {
    let deps: HashMap<&str, Vec<&str>> =
        tasks.iter().map(|t| (t.id.as_str(), t.dependencies.iter().map(String::as_str).collect())).collect();
    fn visit<'a>(
        n: &'a str,
        deps: &HashMap<&'a str, Vec<&'a str>>,
        state: &mut HashMap<&'a str, u8>,
        stack: &mut Vec<&'a str>,
    ) -> Option<Vec<String>> {
        match state.get(n) {
            Some(2) => return None,
            Some(1) => {
                let start = stack.iter().position(|s| *s == n).unwrap_or(0);
                let mut c: Vec<String> = stack[start..].iter().map(|s| s.to_string()).collect();
                c.push(n.to_string());
                return Some(c);
            }
            _ => {}
        }
        state.insert(n, 1);
        stack.push(n);
        for d in deps.get(n).into_iter().flatten() {
            if let Some(c) = visit(d, deps, state, stack) {
                return Some(c);
            }
        }
        stack.pop();
        state.insert(n, 2);
        None
    }
    let mut state = HashMap::new();
    for t in tasks {
        if let Some(c) = visit(t.id.as_str(), &deps, &mut state, &mut Vec::new()) {
            return Some(c);
        }
    }
    None
}

impl Plan {
    /// Replace the verification commands (argv lists). Needs 1..=16 non-empty argvs.
    pub fn replace_verification(&mut self, verification: Vec<Vec<String>>) -> Result<(), DomainError> {
        if verification.is_empty() || verification.len() > 16 {
            return Err(DomainError::Invalid("verification needs 1 to 16 commands".into()));
        }
        if verification.iter().any(|a| a.is_empty() || a[0].trim().is_empty()) {
            return Err(DomainError::Invalid("every verification command needs a non-empty argv".into()));
        }
        self.verification = verification;
        Ok(())
    }
    /// Parse and validate the `plan` argument of `plan_submit`. Collects every issue.
    pub fn from_value(v: &Value) -> Result<Plan, DomainError> {
        let raw: RawPlan = serde_json::from_value(v.clone()).map_err(|e| DomainError::Parse(e.to_string()))?;
        Plan::try_from(raw)
    }
    pub fn tasks(&self) -> &[PlanNode] {
        &self.tasks
    }
    pub fn node(&self, id: &str) -> Option<&PlanNode> {
        self.tasks.iter().find(|t| t.id == id)
    }
    pub fn outcomes(&self) -> &[PlanOutcome] {
        &self.outcomes
    }
    pub fn verification(&self) -> &[Vec<String>] {
        &self.verification
    }
    pub fn deliverable(&self) -> Option<&str> {
        self.deliverable.as_deref()
    }
    pub fn max_parallel_workers(&self) -> Option<u32> {
        self.max_parallel_workers
    }
    /// Concurrent workers allowed for this plan (`max_parallel_workers`, default 3).
    pub fn parallel_limit(&self) -> usize {
        self.max_parallel_workers.map_or(DEFAULT_PARALLEL_WORKERS, |n| n as usize)
    }
    pub fn extra(&self) -> &Map<String, Value> {
        &self.extra
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(tasks: Value) -> Result<Plan, DomainError> {
        Plan::from_value(&json!({"outcomes":[{"id":"o1","statement":"x"}],"tasks":tasks,"verification":[["cargo","test"]],"max_parallel_workers":2}))
    }
    fn t(id: &str, deps: &[&str]) -> Value {
        json!({"id":id,"role":"general","objective":"do","dependencies":deps,"scope":["src/"],"model":"auto","competencies":["backend"]})
    }
    fn err(r: Result<Plan, DomainError>) -> String {
        r.unwrap_err().to_string()
    }

    #[test]
    fn replace_verification_validates_and_replaces() {
        let mut p = plan(json!([t("a", &[])])).unwrap();
        p.replace_verification(vec![vec!["make".into(), "check".into()]]).unwrap();
        assert_eq!(p.verification(), &[vec!["make".to_string(), "check".to_string()]]);
        for bad in [vec![], vec![vec![]], vec![vec!["".to_string()]]] {
            assert!(matches!(p.replace_verification(bad), Err(DomainError::Invalid(_))));
        }
        assert_eq!(p.verification().len(), 1, "failed replacement keeps the old commands");
    }

    #[test]
    fn valid_plan_preserves_unknown_fields() {
        let p = Plan::from_value(&json!({
            "outcomes":[{"id":"o1","after_verification":true}],
            "tasks":[{"id":"a","role":"explorer","objective":"look","dependencies":[],"scope":["a"],"model":"light","competencies":[],"base_sufficiency_reason":"r","isolate":true}],
            "execution_mode":"fast"
        })).unwrap();
        assert_eq!(p.tasks()[0].extra()["isolate"], true);
        assert_eq!(p.extra()["execution_mode"], "fast");
        assert!(p.tasks()[0].is_read_only());
        let back = serde_json::to_value(&p).unwrap();
        assert_eq!(back["tasks"][0]["base_sufficiency_reason"], "r");
        assert_eq!(Plan::from_value(&back).unwrap(), p);
    }
    #[test]
    fn duplicate_ids() {
        assert!(err(plan(json!([t("a", &[]), t("a", &[])]))).contains("duplicate task id"));
    }
    #[test]
    fn unknown_dep() {
        assert!(err(plan(json!([t("a", &["zzz"])]))).contains("unknown dependency"));
    }
    #[test]
    fn cycles() {
        assert!(err(plan(json!([t("a", &["b"]), t("b", &["c"]), t("c", &["a"])]))).contains("cycle"));
        assert!(err(plan(json!([t("a", &["a"])]))).contains("itself"));
    }
    #[test]
    fn diamond_is_not_a_cycle() {
        plan(json!([t("a", &[]), t("b", &["a"]), t("c", &["a"]), t("d", &["b", "c"])])).unwrap();
    }
    #[test]
    fn bad_role_and_competency() {
        let mut v = t("a", &[]);
        v["role"] = json!("code_reviewer");
        v["competencies"] = json!(["backend", "witchcraft"]);
        let e = err(plan(json!([v])));
        assert!(e.contains("invalid role") && e.contains("unknown competency"), "{e}");
    }
    #[test]
    fn node_invariants() {
        let mut v = t("a", &[]);
        v["scope"] = json!([]);
        assert!(err(plan(json!([v]))).contains("scope"));
        let mut v = t("1bad", &[]);
        v["objective"] = json!(" ");
        let e = err(plan(json!([v])));
        assert!(e.contains("invalid") && e.contains("objective"), "{e}");
        let mut v = t("a", &[]);
        v["competencies"] = json!(["backend", "backend"]);
        assert!(err(plan(json!([v]))).contains("duplicate competency"));
    }
    #[test]
    fn empty_plan_and_zero_parallel_invalid() {
        assert!(plan(json!([])).is_err());
        assert!(Plan::from_value(&json!({"tasks":[t("a",&[])],"max_parallel_workers":0})).is_err());
    }
    #[test]
    fn sixteen_competencies() {
        assert_eq!(Competency::ALL.len(), 16);
        let mut v = t("a", &[]);
        v["competencies"] = json!(Competency::ALL.iter().map(|c| c.as_str()).collect::<Vec<_>>());
        plan(json!([v])).unwrap();
    }
    #[test]
    fn defaults() {
        let p = plan(json!([t("a", &[])])).unwrap();
        assert!(!p.tasks()[0].is_read_only());
        assert_eq!(p.tasks()[0].complexity(), Complexity::Normal);
        assert_eq!(p.tasks()[0].role(), Role::General);
    }

    #[test]
    fn parallel_limit_defaults_to_three() {
        let with = |extra: serde_json::Value| {
            let mut v = json!({"tasks":[{"id":"a","role":"general","objective":"o","scope":["x"]}]});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            Plan::from_value(&v).unwrap()
        };
        assert_eq!(with(json!({})).parallel_limit(), 3);
        assert_eq!(with(json!({"max_parallel_workers":5})).parallel_limit(), 5);
        assert_eq!(with(json!({"max_parallel_workers":1})).parallel_limit(), 1);
    }
}
