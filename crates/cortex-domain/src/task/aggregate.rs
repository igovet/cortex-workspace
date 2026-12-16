use super::event::DomainEvent;
use crate::kernel::{DomainError, ProjectId, TaskId};
use crate::planning::{Check, CheckOutcome, Plan, Synthesis};
use crate::routing::Effort;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A task may be replanned at most this many times before it fails.
pub const MAX_REPLANS: u32 = 3;
/// Review/repair cycles allowed before remaining findings are carried to reconciliation.
pub const MAX_REVIEW_CYCLES: u32 = 2;
/// Coordinator fix turns after failing verification before verification is reported as not verified.
pub const MAX_VERIFICATION_FIXES: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Draft,
    Planning,
    Executing,
    Reviewing,
    Verifying,
    Reconciling,
    WaitingUser,
    Completed,
    Failed,
    Cancelled,
    Paused,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
    /// States in which the orchestrator is actively driving work (can be paused / wait for the user).
    pub fn is_active(self) -> bool {
        matches!(self, Self::Planning | Self::Executing | Self::Reviewing | Self::Verifying | Self::Reconciling)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Planning => "planning",
            Self::Executing => "executing",
            Self::Reviewing => "reviewing",
            Self::Verifying => "verifying",
            Self::Reconciling => "reconciling",
            Self::WaitingUser => "waiting_user",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Paused => "paused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TaskOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<String>,
}

impl TaskOptions {
    pub fn new(model: Option<String>, effort: Option<Effort>, language: Option<String>) -> Self {
        let blank = |o: Option<String>| o.filter(|s| !s.trim().is_empty());
        Self { model: blank(model), effort, language: blank(language) }
    }
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
    pub fn effort(&self) -> Option<Effort> {
        self.effort
    }
    pub fn language(&self) -> Option<&str> {
        self.language.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    id: TaskId,
    project_id: ProjectId,
    title: String,
    goal: String,
    state: TaskState,
    #[serde(default)]
    revision: u32,
    #[serde(default)]
    plan: Option<Plan>,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    synthesis: Option<Synthesis>,
    #[serde(default)]
    review_cycle: u32,
    #[serde(default)]
    replans: u32,
    #[serde(default)]
    failure: Option<String>,
    #[serde(default)]
    options: TaskOptions,
    /// State to return to after `WaitingUser` / `Paused`.
    #[serde(default)]
    verification: Vec<Check>,
    #[serde(default)]
    verification_runs: u32,
    #[serde(default)]
    resume_state: Option<TaskState>,
    /// State to return to from `Paused`.
    #[serde(default)]
    paused_from: Option<TaskState>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl Task {
    /// Create a draft task. Title and goal must be non-empty.
    pub fn create(
        project_id: ProjectId,
        title: impl Into<String>,
        goal: impl Into<String>,
        options: TaskOptions,
    ) -> Result<(Self, DomainEvent), DomainError> {
        let (title, goal) = (title.into(), goal.into());
        if title.trim().is_empty() || goal.trim().is_empty() {
            return Err(DomainError::Invalid("task title and goal must not be empty".into()));
        }
        let now = Utc::now();
        let t = Self {
            id: TaskId::generate(),
            project_id,
            title,
            goal,
            state: TaskState::Draft,
            revision: 0,
            plan: None,
            answer: None,
            synthesis: None,
            review_cycle: 0,
            replans: 0,
            failure: None,
            options,
            verification: vec![],
            verification_runs: 0,
            resume_state: None,
            paused_from: None,
            created_at: now,
            updated_at: now,
        };
        let ev = DomainEvent::TaskCreated { task_id: t.id.clone(), at: now };
        Ok((t, ev))
    }

    pub fn id(&self) -> &TaskId {
        &self.id
    }
    pub fn project_id(&self) -> &ProjectId {
        &self.project_id
    }
    pub fn title(&self) -> &str {
        &self.title
    }
    pub fn goal(&self) -> &str {
        &self.goal
    }
    pub fn state(&self) -> TaskState {
        self.state
    }
    pub fn revision(&self) -> u32 {
        self.revision
    }
    pub fn plan(&self) -> Option<&Plan> {
        self.plan.as_ref()
    }
    pub fn answer(&self) -> Option<&str> {
        self.answer.as_deref()
    }
    pub fn synthesis(&self) -> Option<&Synthesis> {
        self.synthesis.as_ref()
    }
    pub fn review_cycle(&self) -> u32 {
        self.review_cycle
    }
    pub fn replans(&self) -> u32 {
        self.replans
    }
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
    pub fn options(&self) -> &TaskOptions {
        &self.options
    }
    /// Checks of the latest verification run.
    pub fn verification(&self) -> &[Check] {
        &self.verification
    }
    pub fn verification_runs(&self) -> u32 {
        self.verification_runs
    }
    pub fn verification_passed(&self) -> bool {
        !self.verification.iter().any(|c| c.outcome() == CheckOutcome::Failed)
    }
    /// A failing verification may still get a coordinator fix turn.
    pub fn may_fix_verification(&self) -> bool {
        !self.verification_passed() && self.verification_runs <= MAX_VERIFICATION_FIXES
    }
    pub fn can_replan(&self) -> bool {
        self.replans < MAX_REPLANS
    }
    /// The review cycle the next review of this revision belongs to (cycles start at 1).
    pub fn next_review_cycle(&self) -> u32 {
        self.review_cycle + 1
    }
    pub fn can_repair(&self) -> bool {
        self.review_cycle < MAX_REVIEW_CYCLES
    }
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }
    pub fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    fn illegal<T>(&self, action: &str) -> Result<T, DomainError> {
        Err(DomainError::IllegalTransition { from: self.state.as_str().into(), action: action.into() })
    }

    fn move_to(&mut self, to: TaskState) -> DomainEvent {
        let from = self.state;
        self.state = to;
        self.updated_at = Utc::now();
        DomainEvent::StateChanged { task_id: self.id.clone(), from, to, at: self.updated_at }
    }

    /// Draft -> Planning.
    pub fn start_planning(&mut self) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Draft => Ok(self.move_to(TaskState::Planning)),
            _ => self.illegal("start planning"),
        }
    }

    /// Owner follow-up on a finished task: revision+1, back to Planning with context.
    pub fn follow_up(&mut self) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Completed | TaskState::Failed => {
                self.revision += 1;
                self.answer = None;
                self.synthesis = None;
                self.failure = None;
                self.review_cycle = 0;
                self.replans = 0;
                self.verification.clear();
                self.verification_runs = 0;
                Ok(self.move_to(TaskState::Planning))
            }
            _ => self.illegal("follow up"),
        }
    }

    /// Planning -> Executing with a validated plan.
    pub fn accept_plan(&mut self, plan: Plan) -> Result<DomainEvent, DomainError> {
        if self.state != TaskState::Planning {
            return self.illegal("accept plan");
        }
        self.plan = Some(plan);
        self.verification.clear();
        self.verification_runs = 0;
        Ok(self.move_to(TaskState::Executing))
    }

    /// Executing | Verifying | Reviewing -> Planning (coordinator asked for a replan).
    pub fn request_replan(&mut self) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Executing | TaskState::Reviewing | TaskState::Verifying => {
                self.replans += 1;
                Ok(self.move_to(TaskState::Planning))
            }
            _ => self.illegal("request replan"),
        }
    }

    /// Executing -> Reviewing.
    pub fn begin_review(&mut self) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Executing => Ok(self.move_to(TaskState::Reviewing)),
            _ => self.illegal("begin review"),
        }
    }

    /// Reviewing -> Verifying (APPROVE).
    pub fn review_approved(&mut self) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Reviewing => Ok(self.move_to(TaskState::Verifying)),
            _ => self.illegal("approve review"),
        }
    }

    /// Reviewing -> Executing with repair nodes (REQUEST_CHANGES / BLOCK).
    pub fn review_rejected(&mut self) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Reviewing => {
                self.review_cycle += 1;
                Ok(self.move_to(TaskState::Executing))
            }
            _ => self.illegal("reject review"),
        }
    }

    /// Executing -> Verifying (no review stage).
    pub fn begin_verification(&mut self) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Executing => Ok(self.move_to(TaskState::Verifying)),
            _ => self.illegal("begin verification"),
        }
    }

    /// Verifying | Executing -> Reconciling (coordinator writes the synthesis).
    /// Records the outcome of a verification run (checks executed by the runtime).
    pub fn record_verification(&mut self, checks: Vec<Check>) -> Result<DomainEvent, DomainError> {
        if self.state != TaskState::Verifying {
            return self.illegal("record verification");
        }
        self.verification_runs += 1;
        self.verification = checks;
        self.updated_at = Utc::now();
        let failed = self.verification.iter().filter(|c| c.outcome() == CheckOutcome::Failed).count() as u32;
        Ok(DomainEvent::VerificationRecorded {
            task_id: self.id.clone(),
            passed: failed == 0,
            failed,
            run: self.verification_runs,
            at: self.updated_at,
        })
    }

    pub fn begin_reconcile(&mut self) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Verifying | TaskState::Executing => Ok(self.move_to(TaskState::Reconciling)),
            _ => self.illegal("begin reconcile"),
        }
    }

    /// Planning -> Completed via `answer_submit`.
    pub fn complete_with_answer(&mut self, answer: impl Into<String>) -> Result<DomainEvent, DomainError> {
        let answer = answer.into();
        match self.state {
            TaskState::Planning => {
                if answer.trim().is_empty() {
                    return Err(DomainError::Invalid("answer must not be empty".into()));
                }
                self.answer = Some(answer);
                Ok(self.move_to(TaskState::Completed))
            }
            _ => self.illegal("answer"),
        }
    }

    /// Reconciling -> Completed via `synthesis_submit`.
    pub fn complete_with_synthesis(&mut self, synthesis: Synthesis) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Reconciling => {
                self.answer = Some(synthesis.text().to_string());
                self.synthesis = Some(synthesis);
                Ok(self.move_to(TaskState::Completed))
            }
            _ => self.illegal("complete with synthesis"),
        }
    }

    /// Any active state -> WaitingUser (remembers where to resume).
    /// Coordinator corrects the verification commands of the accepted plan (runtime re-verifies).
    pub fn revise_verification(&mut self, verification: Vec<Vec<String>>) -> Result<DomainEvent, DomainError> {
        match self.state {
            TaskState::Executing | TaskState::Reviewing | TaskState::Verifying | TaskState::Reconciling => {}
            _ => return self.illegal("revise verification"),
        }
        let plan = self.plan.as_mut().ok_or_else(|| DomainError::Invalid("task has no plan".into()))?;
        plan.replace_verification(verification)?;
        self.updated_at = Utc::now();
        Ok(DomainEvent::Note { text: "verification commands revised".into(), at: self.updated_at })
    }

    pub fn wait_for_user(&mut self) -> Result<DomainEvent, DomainError> {
        if !self.state.is_active() {
            return self.illegal("wait for user");
        }
        self.resume_state = Some(self.state);
        Ok(self.move_to(TaskState::WaitingUser))
    }

    /// WaitingUser -> the state it came from.
    pub fn user_answered(&mut self) -> Result<DomainEvent, DomainError> {
        if self.state != TaskState::WaitingUser {
            return self.illegal("resume after answer");
        }
        let to = self.resume_state.take().unwrap_or(TaskState::Planning);
        Ok(self.move_to(to))
    }

    /// Any active state -> Paused (remembers where to resume).
    pub fn pause(&mut self) -> Result<DomainEvent, DomainError> {
        if !self.state.is_active() && self.state != TaskState::WaitingUser {
            return self.illegal("pause");
        }
        self.paused_from = Some(self.state);
        Ok(self.move_to(TaskState::Paused))
    }

    /// Paused -> previous state.
    pub fn resume(&mut self) -> Result<DomainEvent, DomainError> {
        if self.state != TaskState::Paused {
            return self.illegal("resume");
        }
        let to = self.paused_from.take().unwrap_or(TaskState::WaitingUser);
        Ok(self.move_to(to))
    }

    /// Any non-terminal state -> Failed.
    pub fn fail(&mut self, reason: impl Into<String>) -> Result<DomainEvent, DomainError> {
        if self.state.is_terminal() {
            return self.illegal("fail");
        }
        self.failure = Some(reason.into());
        Ok(self.move_to(TaskState::Failed))
    }

    /// Any non-terminal state -> Cancelled.
    pub fn cancel(&mut self) -> Result<DomainEvent, DomainError> {
        if self.state.is_terminal() {
            return self.illegal("cancel");
        }
        Ok(self.move_to(TaskState::Cancelled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use TaskState::*;

    fn plan() -> Plan {
        Plan::from_value(&json!({"outcomes":[{"id":"o"}],"tasks":[{"id":"a","role":"general","objective":"o","scope":["x"],"competencies":["backend"]}]})).unwrap()
    }
    fn task_in(state: TaskState) -> Task {
        let (mut t, _) = Task::create(ProjectId::parse("p_1").unwrap(), "t", "goal", TaskOptions::default()).unwrap();
        t.state = state;
        if state == WaitingUser {
            t.resume_state = Some(Executing);
        }
        if state == Paused {
            t.paused_from = Some(Executing);
        }
        t
    }
    type Op = (&'static str, fn(&mut Task) -> Result<DomainEvent, DomainError>);
    fn ops() -> Vec<Op> {
        vec![
            ("start_planning", |t| t.start_planning()),
            ("follow_up", |t| t.follow_up()),
            ("accept_plan", |t| t.accept_plan(plan())),
            ("request_replan", |t| t.request_replan()),
            ("begin_review", |t| t.begin_review()),
            ("review_approved", |t| t.review_approved()),
            ("review_rejected", |t| t.review_rejected()),
            ("begin_verification", |t| t.begin_verification()),
            ("begin_reconcile", |t| t.begin_reconcile()),
            ("complete_with_answer", |t| t.complete_with_answer("a")),
            ("complete_with_synthesis", |t| {
                t.complete_with_synthesis(Synthesis::from_value(&json!({"text":"s","outcomes":[]})).unwrap())
            }),
            ("wait_for_user", |t| t.wait_for_user()),
            ("user_answered", |t| t.user_answered()),
            ("pause", |t| t.pause()),
            ("resume", |t| t.resume()),
            ("fail", |t| t.fail("x")),
            ("cancel", |t| t.cancel()),
        ]
    }

    /// (op, from-state, expected to-state) — every legal transition.
    #[test]
    fn revise_verification_needs_plan_and_active_state() {
        let v = || vec![vec!["cargo".to_string(), "test".to_string()]];
        for st in [Executing, Reviewing, Verifying, Reconciling] {
            let mut t = task_in(st);
            t.plan = Some(plan());
            t.revise_verification(v()).unwrap();
            assert_eq!(t.plan().unwrap().verification(), v().as_slice());
        }
        for st in [Draft, Planning, WaitingUser, Completed, Failed, Cancelled, Paused] {
            let mut t = task_in(st);
            t.plan = Some(plan());
            assert!(matches!(t.revise_verification(v()), Err(DomainError::IllegalTransition { .. })), "{st:?}");
        }
        let mut t = task_in(Executing);
        assert!(matches!(t.revise_verification(v()), Err(DomainError::Invalid(_))), "no plan");
        t.plan = Some(plan());
        assert!(t.revise_verification(vec![]).is_err());
    }

    #[test]
    fn empty_answer_is_rejected_without_changing_state() {
        let mut t = task_in(Planning);
        assert!(matches!(t.complete_with_answer("  "), Err(DomainError::Invalid(_))));
        assert_eq!(t.state(), Planning);
        assert!(t.answer().is_none());
    }

    const LEGAL: &[(&str, TaskState, TaskState)] = &[
        ("start_planning", Draft, Planning),
        ("follow_up", Completed, Planning),
        ("follow_up", Failed, Planning),
        ("accept_plan", Planning, Executing),
        ("request_replan", Executing, Planning),
        ("request_replan", Reviewing, Planning),
        ("request_replan", Verifying, Planning),
        ("begin_review", Executing, Reviewing),
        ("review_approved", Reviewing, Verifying),
        ("review_rejected", Reviewing, Executing),
        ("begin_verification", Executing, Verifying),
        ("begin_reconcile", Verifying, Reconciling),
        ("begin_reconcile", Executing, Reconciling),
        ("complete_with_answer", Planning, Completed),
        ("complete_with_synthesis", Reconciling, Completed),
        ("wait_for_user", Planning, WaitingUser),
        ("wait_for_user", Executing, WaitingUser),
        ("wait_for_user", Reviewing, WaitingUser),
        ("wait_for_user", Verifying, WaitingUser),
        ("wait_for_user", Reconciling, WaitingUser),
        ("user_answered", WaitingUser, Executing),
        ("pause", Planning, Paused),
        ("pause", Executing, Paused),
        ("pause", Reviewing, Paused),
        ("pause", Verifying, Paused),
        ("pause", Reconciling, Paused),
        ("pause", WaitingUser, Paused),
        ("resume", Paused, Executing),
    ];

    const ALL: [TaskState; 11] =
        [Draft, Planning, Executing, Reviewing, Verifying, Reconciling, WaitingUser, Completed, Failed, Cancelled, Paused];

    #[test]
    fn transition_table_is_exact() {
        for (name, op) in ops() {
            for from in ALL {
                let mut t = task_in(from);
                let r = op(&mut t);
                // fail / cancel are legal from every non-terminal state
                let universal = matches!(name, "fail" | "cancel") && !from.is_terminal();
                let target = if name == "fail" { Failed } else { Cancelled };
                let from_table = LEGAL.iter().find(|(n, f, _)| *n == name && *f == from).copied();
                let expected = if universal { Some((name, from, target)) } else { from_table };
                let expected = expected.as_ref();
                match (r, expected) {
                    (Ok(DomainEvent::StateChanged { from: f, to, .. }), Some((_, _, exp))) => {
                        assert_eq!((f, to, t.state), (from, *exp, *exp), "{name} from {from:?}");
                    }
                    (Err(DomainError::IllegalTransition { .. }), None) => {
                        assert_eq!(t.state, from, "{name} must not mutate on error");
                    }
                    (r, e) => panic!("{name} from {from:?}: got {r:?}, expected {e:?}"),
                }
            }
        }
    }

    #[test]
    fn full_happy_path() {
        let mut t = task_in(Draft);
        t.start_planning().unwrap();
        t.accept_plan(plan()).unwrap();
        t.begin_review().unwrap();
        t.review_rejected().unwrap();
        assert_eq!(t.review_cycle, 1);
        t.begin_review().unwrap();
        t.review_approved().unwrap();
        t.begin_reconcile().unwrap();
        t.complete_with_synthesis(Synthesis::from_value(&json!({"text":"done","outcomes":[]})).unwrap()).unwrap();
        assert_eq!(t.state, Completed);
        assert_eq!(t.answer(), Some("done"));
        t.follow_up().unwrap();
        assert_eq!((t.state, t.revision, t.review_cycle), (Planning, 1, 0));
        assert!(t.answer.is_none());
    }

    #[test]
    fn wait_and_resume_returns_to_origin() {
        let mut t = task_in(Verifying);
        t.wait_for_user().unwrap();
        t.pause().unwrap();
        assert_eq!(t.state, Paused);
        t.resume().unwrap();
        assert_eq!(t.state, WaitingUser);
        t.user_answered().unwrap();
        assert_eq!(t.state, Verifying);
    }

    #[test]
    fn invalid_plan_is_rejected_without_state_change() {
        let t = task_in(Planning);
        assert!(Plan::from_value(&json!({"tasks":[]})).is_err());
        assert_eq!(t.state, Planning);
        assert!(t.plan().is_none());
    }

    #[test]
    fn fail_records_reason_and_replan_counts() {
        let mut t = task_in(Executing);
        t.request_replan().unwrap();
        assert_eq!(t.replans, 1);
        t.fail("nope").unwrap();
        assert_eq!(t.failure.as_deref(), Some("nope"));
    }

    #[test]
    fn create_enforces_invariants_and_emits_event() {
        let p = ProjectId::parse("p_1").unwrap();
        assert!(Task::create(p.clone(), " ", "g", TaskOptions::default()).is_err());
        assert!(Task::create(p.clone(), "t", "", TaskOptions::default()).is_err());
        let (t, ev) = Task::create(p, "t", "g", TaskOptions::default()).unwrap();
        assert_eq!(t.state(), Draft);
        assert!(matches!(ev, DomainEvent::TaskCreated { ref task_id, .. } if task_id == t.id()));
    }

    #[test]
    fn options_blank_strings_dropped() {
        let o = TaskOptions::new(Some(" ".into()), Some(Effort::High), Some("ru".into()));
        assert_eq!((o.model(), o.effort(), o.language()), (None, Some(Effort::High), Some("ru")));
    }

    #[test]
    fn serde_roundtrip() {
        let t = task_in(Executing);
        let back: Task = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back, t);
        assert_eq!(serde_json::to_value(&t).unwrap()["state"], "executing");
    }

    fn check(name: &str, outcome: &str) -> crate::planning::Check {
        serde_json::from_value(json!({"name":name,"outcome":outcome,"command":["cargo","test"]})).unwrap()
    }

    #[test]
    fn verification_is_recorded_only_while_verifying() {
        let mut t = task_in(Executing);
        assert!(t.record_verification(vec![check("a", "passed")]).is_err());
        let mut t = task_in(Verifying);
        let ev = t.record_verification(vec![check("a", "passed"), check("b", "failed")]).unwrap();
        assert!(matches!(ev, DomainEvent::VerificationRecorded { passed: false, failed: 1, run: 1, .. }));
        assert_eq!((t.verification().len(), t.verification_runs()), (2, 1));
        assert!(!t.verification_passed());
        assert!(t.may_fix_verification());
        t.record_verification(vec![check("b", "failed")]).unwrap();
        assert!(t.may_fix_verification(), "second failing run may still be fixed");
        t.record_verification(vec![check("b", "failed")]).unwrap();
        assert!(!t.may_fix_verification(), "budget of fix turns exhausted");
        t.record_verification(vec![]).unwrap();
        assert!(t.verification_passed() && !t.may_fix_verification());
    }

    #[test]
    fn new_plan_and_follow_up_reset_verification() {
        let mut t = task_in(Verifying);
        t.record_verification(vec![check("a", "failed")]).unwrap();
        t.request_replan().unwrap();
        t.accept_plan(plan()).unwrap();
        assert_eq!((t.verification().len(), t.verification_runs()), (0, 0));
        let mut t = task_in(Verifying);
        t.record_verification(vec![check("a", "failed")]).unwrap();
        t.fail("x").unwrap();
        t.follow_up().unwrap();
        assert_eq!(t.verification_runs(), 0);
    }

    #[test]
    fn budgets_for_replans_and_review_cycles() {
        let mut t = task_in(Executing);
        assert!(t.can_replan() && t.can_repair());
        for _ in 0..MAX_REPLANS {
            t.request_replan().unwrap();
            t.accept_plan(plan()).unwrap();
        }
        assert!(!t.can_replan());
        for _ in 0..MAX_REVIEW_CYCLES {
            t.begin_review().unwrap();
            t.review_rejected().unwrap();
        }
        assert!(!t.can_repair());
    }
}
