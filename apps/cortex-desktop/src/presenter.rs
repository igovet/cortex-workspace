//! Pure presentation logic: view model -> display rows. No Slint types, no IO, no clock
//! (callers pass `now`). `ui_bridge` converts these rows into Slint structs.

use crate::error_text::{humanize_error, humanize_note, Humanized};
use crate::strings::*;
use crate::view_model::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiStatus {
    Idle,
    Running,
    Warning,
    Danger,
    Okay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRowData {
    pub id: String,
    pub name: String,
    pub root: String,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRowData {
    pub id: String,
    pub title: String,
    pub status: UiStatus,
    pub status_label: String,
    pub updated: String,
    pub selected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedKindData {
    Owner,
    Coordinator,
    Code,
    Worker,
    PlanHead,
    PlanNode,
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedRowData {
    pub id: String,
    pub kind: FeedKindData,
    pub title: String,
    pub text: String,
    pub status: UiStatus,
    pub status_label: String,
    pub route: String,
    pub detail: String,
    pub first: bool,
}

impl FeedRowData {
    fn base(id: String, kind: FeedKindData) -> Self {
        Self {
            id,
            kind,
            title: String::new(),
            text: String::new(),
            status: UiStatus::Idle,
            status_label: String::new(),
            route: String::new(),
            detail: String::new(),
            first: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRowData {
    pub name: String,
    pub status: UiStatus,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionData {
    pub id: String,
    pub from: String,
    pub text: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultData {
    pub text: String,
    pub checks: Vec<CheckRowData>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPageData {
    pub id: String,
    pub title: String,
    pub status: UiStatus,
    pub status_label: String,
    pub active: bool,
    /// "Остановить" is shown (active, waiting or paused tasks only).
    pub stop_visible: bool,
    pub feed: Vec<FeedRowData>,
    pub question: Option<QuestionData>,
    pub result: Option<ResultData>,
}

pub fn task_state_status(state: TaskState) -> UiStatus {
    match state {
        TaskState::Draft | TaskState::Cancelled | TaskState::Paused => UiStatus::Idle,
        TaskState::Planning
        | TaskState::Executing
        | TaskState::Reviewing
        | TaskState::Verifying
        | TaskState::Reconciling => UiStatus::Running,
        TaskState::WaitingUser => UiStatus::Warning,
        TaskState::Completed => UiStatus::Okay,
        TaskState::Failed => UiStatus::Danger,
    }
}

/// The stop button makes sense only while the task is not finished: active, waiting or paused.
pub fn stop_visible(state: TaskState) -> bool {
    state.is_active() || state == TaskState::Paused
}

/// Banner text for a failed user action: `<prefix>: <Russian reason>`, raw reason as detail.
pub fn action_error(prefix: &str, raw: &str) -> Humanized {
    let h = humanize_error(raw);
    match h.detail {
        Some(_) => Humanized { text: format!("{prefix}: {}", h.text), detail: h.detail },
        None => {
            let core = h.text.strip_prefix("Ошибка: ").unwrap_or(&h.text).to_string();
            Humanized { text: format!("{prefix}: {core}"), detail: None }
        }
    }
}

pub fn node_status(s: NodeStatus) -> UiStatus {
    match s {
        NodeStatus::Pending => UiStatus::Idle,
        NodeStatus::Running => UiStatus::Running,
        NodeStatus::Completed => UiStatus::Okay,
        NodeStatus::Failed => UiStatus::Danger,
    }
}

pub fn check_status(s: CheckStatus) -> UiStatus {
    match s {
        CheckStatus::Passed => UiStatus::Okay,
        CheckStatus::Failed => UiStatus::Danger,
        CheckStatus::Skipped => UiStatus::Idle,
    }
}

pub fn project_rows(projects: &[ProjectItem], selected: Option<&str>) -> Vec<ProjectRowData> {
    projects
        .iter()
        .map(|p| ProjectRowData {
            id: p.id.clone(),
            name: p.name.clone(),
            root: p.root.clone(),
            selected: selected == Some(p.id.as_str()),
        })
        .collect()
}

pub fn task_rows(tasks: &[TaskItem], selected: Option<&str>, now: i64) -> Vec<TaskRowData> {
    tasks
        .iter()
        .map(|t| TaskRowData {
            id: t.id.clone(),
            title: t.title.clone(),
            status: task_state_status(t.state),
            status_label: task_state_label(t.state).into(),
            updated: relative_time(now, t.updated_at),
            selected: selected == Some(t.id.as_str()),
        })
        .collect()
}

/// A text segment of a coordinator message: prose or fenced code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub code: bool,
    pub text: String,
}

/// Splits text on ``` fences. An unterminated fence is treated as code to the end.
pub fn split_markdown(text: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    for (i, part) in text.split("```").enumerate() {
        let code = i % 2 == 1;
        let body = if code {
            // Drop the optional language tag on the first line.
            match part.split_once('\n') {
                Some((first, rest)) if !first.contains(' ') => rest,
                _ => part,
            }
            .trim_matches('\n')
        } else {
            part.trim()
        };
        if !body.is_empty() {
            out.push(Segment { code, text: body.to_string() });
        }
    }
    out
}

fn worker_row(w: &WorkerView) -> FeedRowData {
    let mut r = FeedRowData::base(w.id.clone(), FeedKindData::Worker);
    r.title = role_label(&w.role);
    r.text = w.objective.clone();
    r.status = node_status(w.status);
    r.status_label = node_status_label(w.status).into();
    r.route = w.route.clone().unwrap_or_default();
    r.detail = w.summary.clone().unwrap_or_default();
    r
}

fn plan_rows(plan: &PlanView) -> Vec<FeedRowData> {
    if plan.nodes.is_empty() {
        return vec![];
    }
    let mut head = FeedRowData::base("plan".into(), FeedKindData::PlanHead);
    head.title = "План".into();
    let mut rows = vec![head];
    for n in &plan.nodes {
        let mut r = FeedRowData::base(format!("plan:{}", n.id), FeedKindData::PlanNode);
        r.title = format!("{} · {}", n.id, role_label(&n.role));
        r.text = n.objective.clone();
        r.status = node_status(n.status);
        r.status_label = node_status_label(n.status).into();
        rows.push(r);
    }
    rows
}

/// Flat feed: items in order; the plan block is inserted before the first worker
/// (or at the end when no worker started yet).
pub fn feed_rows(feed: &[FeedItem], plan: Option<&PlanView>) -> Vec<FeedRowData> {
    let plan_block = plan.map(plan_rows).unwrap_or_default();
    let mut plan_block = Some(plan_block);
    let mut out = Vec::new();
    let mut prev_coordinator = false;
    for item in feed {
        if matches!(item, FeedItem::Worker(_)) {
            if let Some(p) = plan_block.take() {
                out.extend(p);
            }
        }
        let is_coord = matches!(item, FeedItem::Coordinator { .. });
        match item {
            FeedItem::Owner { id, text } => {
                let mut r = FeedRowData::base(id.clone(), FeedKindData::Owner);
                r.text = text.clone();
                out.push(r);
            }
            FeedItem::Coordinator { id, text } => {
                let mut first = !prev_coordinator;
                for (i, seg) in split_markdown(text).into_iter().enumerate() {
                    let kind = if seg.code { FeedKindData::Code } else { FeedKindData::Coordinator };
                    let mut r = FeedRowData::base(format!("{id}#{i}"), kind);
                    r.text = seg.text;
                    if !seg.code {
                        r.first = first;
                        first = false;
                    }
                    out.push(r);
                }
            }
            FeedItem::Worker(w) => out.push(worker_row(w)),
            FeedItem::Note { id, text } => {
                let mut r = FeedRowData::base(id.clone(), FeedKindData::Note);
                r.text = humanize_note(text).text;
                out.push(r);
            }
            FeedItem::Failure { id, text } => {
                let h = humanize_error(text);
                let mut r = FeedRowData::base(id.clone(), FeedKindData::Note);
                r.text = h.text;
                r.detail = h.detail.unwrap_or_default();
                r.status = UiStatus::Danger;
                out.push(r);
            }
        }
        prev_coordinator = is_coord;
    }
    if let Some(p) = plan_block {
        out.extend(p);
    }
    out
}

pub fn task_page(view: &TaskView) -> TaskPageData {
    TaskPageData {
        id: view.id.clone(),
        title: view.title.clone(),
        status: task_state_status(view.state),
        status_label: task_state_label(view.state).into(),
        active: view.state.is_active(),
        stop_visible: stop_visible(view.state),
        feed: feed_rows(&view.feed, view.plan.as_ref()),
        question: view.question.as_ref().map(|q| QuestionData {
            id: q.id.clone(),
            from: q.from.clone(),
            text: q.text.clone(),
            options: q.options.clone(),
        }),
        result: view.result.as_ref().map(|r| ResultData {
            text: r.text.clone(),
            checks: r
                .checks
                .iter()
                .map(|c| CheckRowData {
                    name: c.name.clone(),
                    status: check_status(c.status),
                    label: check_status_label(c.status).into(),
                })
                .collect(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(id: &str) -> WorkerView {
        WorkerView {
            id: id.into(),
            role: "explorer".into(),
            objective: "obj".into(),
            status: NodeStatus::Running,
            route: Some("claude/haiku low".into()),
            summary: None,
        }
    }

    #[test]
    fn state_to_status_and_label() {
        assert_eq!(task_state_status(TaskState::WaitingUser), UiStatus::Warning);
        assert_eq!(task_state_status(TaskState::Executing), UiStatus::Running);
        assert_eq!(task_state_status(TaskState::Completed), UiStatus::Okay);
        assert_eq!(task_state_status(TaskState::Failed), UiStatus::Danger);
        assert_eq!(task_state_status(TaskState::Cancelled), UiStatus::Idle);
        assert_eq!(task_state_label(TaskState::WaitingUser), "Ждёт ответа");
    }

    #[test]
    fn relative_time_russian_plurals() {
        assert_eq!(relative_time(100, 90), "только что");
        assert_eq!(relative_time(1000, 1000 - 60), "1 минуту назад");
        assert_eq!(relative_time(1000, 1000 - 180), "3 минуты назад");
        assert_eq!(relative_time(10_000, 10_000 - 300), "5 минут назад");
        assert_eq!(relative_time(10_000, 10_000 - 11 * 60), "11 минут назад");
        assert_eq!(relative_time(100_000, 100_000 - 2 * 3600), "2 часа назад");
        assert_eq!(relative_time(1_000_000, 1_000_000 - 86_400 * 5), "5 дней назад");
        assert_eq!(relative_time(5, 10), "только что");
    }

    #[test]
    fn markdown_split_prose_and_code() {
        let s = split_markdown("до\n```rust\nlet x = 1;\n```\nпосле");
        assert_eq!(
            s,
            vec![
                Segment { code: false, text: "до".into() },
                Segment { code: true, text: "let x = 1;".into() },
                Segment { code: false, text: "после".into() },
            ]
        );
        assert_eq!(split_markdown("```\nraw\n```"), vec![Segment { code: true, text: "raw".into() }]);
        assert_eq!(split_markdown("a ```b"), vec![
            Segment { code: false, text: "a".into() },
            Segment { code: true, text: "b".into() },
        ]);
        assert!(split_markdown("  ").is_empty());
    }

    #[test]
    fn feed_inserts_plan_before_first_worker_and_labels_first_coordinator() {
        let plan = PlanView {
            nodes: vec![PlanNodeView { id: "n1".into(), role: "general".into(), objective: "x".into(), status: NodeStatus::Pending }],
        };
        let feed = vec![
            FeedItem::Owner { id: "o".into(), text: "goal".into() },
            FeedItem::Coordinator { id: "c1".into(), text: "a".into() },
            FeedItem::Coordinator { id: "c2".into(), text: "b".into() },
            FeedItem::Worker(worker("w1")),
        ];
        let rows = feed_rows(&feed, Some(&plan));
        let kinds: Vec<_> = rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                FeedKindData::Owner,
                FeedKindData::Coordinator,
                FeedKindData::Coordinator,
                FeedKindData::PlanHead,
                FeedKindData::PlanNode,
                FeedKindData::Worker
            ]
        );
        assert!(rows[1].first);
        assert!(!rows[2].first);
        assert_eq!(rows[4].title, "n1 · Исполнитель");
        assert_eq!(rows[5].title, "Разведчик");
        assert_eq!(rows[5].route, "claude/haiku low");
    }

    #[test]
    fn plan_goes_last_without_workers_and_empty_plan_is_skipped() {
        let plan = PlanView { nodes: vec![PlanNodeView { id: "n1".into(), role: "r".into(), objective: "x".into(), status: NodeStatus::Failed }] };
        let feed = vec![FeedItem::Owner { id: "o".into(), text: "g".into() }];
        let rows = feed_rows(&feed, Some(&plan));
        assert_eq!(rows.last().unwrap().kind, FeedKindData::PlanNode);
        assert_eq!(rows.last().unwrap().status, UiStatus::Danger);
        assert_eq!(feed_rows(&feed, Some(&PlanView::default())).len(), 1);
    }

    #[test]
    fn code_blocks_split_out_and_label_only_once() {
        let feed = vec![FeedItem::Coordinator { id: "c".into(), text: "x\n```\ncode\n```\ny".into() }];
        let rows = feed_rows(&feed, None);
        assert_eq!(rows.len(), 3);
        assert!(rows[0].first && !rows[2].first);
        assert_eq!(rows[1].kind, FeedKindData::Code);
    }

    #[test]
    fn task_page_maps_question_result_and_activity() {
        let v = TaskView {
            id: "t".into(),
            title: "T".into(),
            state: TaskState::WaitingUser,
            feed: vec![],
            plan: None,
            question: Some(QuestionView { id: "q".into(), from: "К".into(), text: "?".into(), options: vec!["a".into()] }),
            result: Some(ResultView { text: "r".into(), checks: vec![CheckView { name: "c".into(), status: CheckStatus::Failed }] }),
        };
        let p = task_page(&v);
        assert!(p.active);
        assert_eq!(p.status, UiStatus::Warning);
        assert_eq!(p.question.unwrap().options, vec!["a"]);
        let c = &p.result.unwrap().checks[0];
        assert_eq!((c.status, c.label.as_str()), (UiStatus::Danger, "Провалена"));
        let mut done = v.clone();
        done.state = TaskState::Completed;
        assert!(!task_page(&done).active);
    }

    #[test]
    fn failure_is_a_danger_note_row() {
        let feed = vec![FeedItem::Failure { id: "f".into(), text: "Ошибка: x".into() }, FeedItem::Note { id: "n".into(), text: "ок".into() }];
        let rows = feed_rows(&feed, None);
        assert_eq!((rows[0].kind, rows[0].status), (FeedKindData::Note, UiStatus::Danger));
        assert_eq!((rows[1].kind, rows[1].status), (FeedKindData::Note, UiStatus::Idle));
    }

    #[test]
    fn stop_is_visible_only_for_active_waiting_or_paused_tasks() {
        use TaskState::*;
        for st in [Planning, Executing, Reviewing, Verifying, Reconciling, WaitingUser, Paused] {
            assert!(stop_visible(st), "{st:?}");
        }
        for st in [Draft, Completed, Failed, Cancelled] {
            assert!(!stop_visible(st), "{st:?}");
        }
        let v = TaskView { id: "t".into(), title: "T".into(), state: Failed, feed: vec![], plan: None, question: None, result: None };
        assert!(!task_page(&v).stop_visible);
        let mut v2 = v.clone();
        v2.state = Executing;
        assert!(task_page(&v2).stop_visible);
    }

    #[test]
    fn failure_row_is_russian_with_raw_detail_underneath() {
        let feed = vec![FeedItem::Failure { id: "f".into(), text: "no usable coordinator route".into() }];
        let r = &feed_rows(&feed, None)[0];
        assert_eq!(r.status, UiStatus::Danger);
        assert!(r.text.starts_with("Не найден доступный маршрут для координатора"));
        assert_eq!(r.detail, "no usable coordinator route");
        let unknown = feed_rows(&[FeedItem::Failure { id: "f".into(), text: "weird".into() }], None);
        assert_eq!((unknown[0].text.as_str(), unknown[0].detail.as_str()), ("Ошибка: weird", ""));
    }

    #[test]
    fn domain_notes_are_shown_as_muted_russian_system_notes() {
        let feed = vec![FeedItem::Note { id: "n".into(), text: "node n1: no alternative route; reusing an avoided one".into() }];
        let r = &feed_rows(&feed, None)[0];
        assert_eq!((r.kind, r.status), (FeedKindData::Note, UiStatus::Idle));
        assert_eq!(r.text, "Для задачи n1 нет другого маршрута, использован прежний");
    }

    #[test]
    fn action_errors_get_a_prefix_and_keep_raw_detail() {
        let e = action_error("Не удалось создать задачу", "invalid: project root `/x` does not exist");
        assert_eq!(e.text, "Не удалось создать задачу: Папка проекта не существует");
        assert_eq!(e.detail.as_deref(), Some("project root `/x` does not exist"));
        let u = action_error("Не удалось отправить ответ", "диск недоступен");
        assert_eq!((u.text.as_str(), u.detail), ("Не удалось отправить ответ: диск недоступен".to_string().as_str(), None));
    }

    #[test]
    fn rows_mark_selection() {
        let ps = vec![ProjectItem { id: "p1".into(), name: "A".into(), root: "/a".into() }];
        assert!(project_rows(&ps, Some("p1"))[0].selected);
        assert!(!project_rows(&ps, None)[0].selected);
        let ts = vec![TaskItem { id: "t".into(), project_id: "p1".into(), title: "x".into(), state: TaskState::Completed, updated_at: 0 }];
        let r = task_rows(&ts, Some("t"), 7200);
        assert!(r[0].selected);
        assert_eq!(r[0].updated, "2 часа назад");
        assert_eq!(r[0].status_label, "Готово");
    }
}
