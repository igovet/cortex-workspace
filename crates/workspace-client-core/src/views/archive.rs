//! Archive rows and cleanup wording. Unknown retention is not a deadline.
use super::{
    git_actions::ARCHIVE_STOP_UNCONFIRMED,
    phone_words::day,
    review::{acceptance, accepted_version_suffix, result},
};
use crate::{
    model::*,
    store::{TaskView, WorkspaceIndex},
};
use chrono::{DateTime, TimeZone, Timelike, Utc};
use std::{cmp::Ordering, sync::Arc};

const DAY: i128 = 86_400_000;

pub fn short_date(at: &DateTime<impl TimeZone>) -> String {
    day(at)
}
pub fn size_text(mb: f64) -> String {
    if mb >= 1024.0 {
        let gb = mb / 1024.0;
        // At an exactly representable decimal midpoint, JS toFixed rounds up.
        let tenth = gb * 10.0;
        if matches!(gb.fract(), 0.25 | 0.75) {
            format!("{:.1} GB", tenth.ceil() / 10.0)
        } else {
            format!("{gb:.1} GB")
        }
    } else {
        format!("{} MB", (mb + 0.5).floor() as i64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveOutcome {
    Committed,
    Merged,
    AsIs,
    Cancel,
    External,
    Unconfirmed,
    Done,
    Draft,
    Unfinished,
}
impl ArchiveOutcome {
    pub fn words(self) -> (&'static str, &'static str) {
        let text = match self {
            Self::Committed => "Committed",
            Self::Merged => "Merged",
            Self::AsIs => "Closed as is",
            Self::Cancel => "Cancelled",
            Self::External => "Done outside the app",
            Self::Unconfirmed => "Closed by you · Not verified",
            Self::Done => "Done",
            Self::Draft => "Not started",
            Self::Unfinished => "Unfinished",
        };
        (
            text,
            if self == Self::Merged {
                "st-merge"
            } else {
                "st-idle"
            },
        )
    }
}
pub const OUTCOME_FILTERS: [(ArchiveOutcome, &str); 4] = [
    (ArchiveOutcome::Committed, "Committed"),
    (ArchiveOutcome::Merged, "Merged"),
    (ArchiveOutcome::AsIs, "Closed as is"),
    (ArchiveOutcome::Cancel, "Cancelled"),
];

pub fn outcome_of(v: &TaskView) -> ArchiveOutcome {
    use ArchiveOutcome::*;
    let f = v.presentation();
    let a = f.archive.as_ref();
    if a.and_then(|a| a.previous_status.as_deref()) == Some("draft") {
        Draft
    } else if f.closed_as == Some(ClosedAs::Unconfirmed) {
        Unconfirmed
    } else if a.is_some_and(|a| a.unfinished == Some(true)) {
        Unfinished
    } else if f
        .integration
        .as_ref()
        .is_some_and(|i| i.method == IntegrationMethod::Commit)
    {
        Committed
    } else if f.work == Some(WorkState::Merged) {
        Merged
    } else {
        match f.closed_as {
            Some(ClosedAs::AsIs) => AsIs,
            Some(ClosedAs::Cancel) => Cancel,
            Some(ClosedAs::External) => External,
            Some(ClosedAs::Unconfirmed) => Unconfirmed,
            None => Done,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaysLeft {
    Days(i64),
    Never,
    Unknown,
}
pub fn days_left(n: DaysLeft) -> Option<String> {
    match n {
        DaysLeft::Never => Some("No automatic cleanup".into()),
        DaysLeft::Days(n) if n <= 0 => Some("Due now".into()),
        DaysLeft::Days(n) => Some(format!("{n} day{} left", if n == 1 { "" } else { "s" })),
        DaysLeft::Unknown => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveGroup {
    Soon,
    Later,
    Blocked,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveRow {
    pub view: Arc<TaskView>,
    pub group: Option<ArchiveGroup>,
    pub left: DaysLeft,
    pub percent: Option<u8>,
    pub outcome: ArchiveOutcome,
    pub outcome_text: &'static str,
    pub outcome_tone: &'static str,
    pub sub: String,
    pub size: Option<serde_json::Number>,
    pub blocker: Option<String>,
    pub status: Option<(&'static str, &'static str)>,
}

pub fn purge_blocker(index: &WorkspaceIndex, v: &TaskView) -> Option<&'static str> {
    let f = v.presentation();
    if f.archive.is_none() {
        return Some("Task is not archived");
    }
    if v.offline() {
        return Some("Machine offline");
    }
    if f.work == Some(WorkState::Unmerged) {
        return Some("Unmerged work needs explicit discard confirmation");
    }
    if f.unexpected_changes == Some(true) {
        return Some("Unexpected workspace changes");
    }
    if v.process() != Some(ProcessState::Stopped) {
        return Some("Live or unknown process");
    }
    if [&index.views, &index.planning]
        .into_iter()
        .flat_map(|rows| rows.rows())
        .any(|(key, task)| {
            key.project == v.key.project
                && task.task.status != Some(TaskStatus::Done)
                && task.presentation().archive.is_none()
                && task
                    .task
                    .dependencies
                    .as_ref()
                    .is_some_and(|deps| deps.contains(&v.key.task_id))
        })
    {
        return Some("An active dependent task still needs this result");
    }
    None
}

pub fn closed_as_is(v: &TaskView) -> String {
    let a = acceptance(v);
    if v.presentation().not_verified_by_cortex == Some(true)
        || a.is_none() && !result(v).is_some_and(|r| r.automatic_ready == Some(true))
    {
        "Closed as is, not verified".into()
    } else if let Some(a) = a {
        format!("Closed as is, accepted{}", accepted_version_suffix(a))
    } else {
        "Closed as is, verified".into()
    }
}

pub fn archive_row(
    index: &WorkspaceIndex,
    v: Arc<TaskView>,
    now: &DateTime<impl TimeZone>,
) -> ArchiveRow {
    use ArchiveOutcome::*;
    let f = v.presentation();
    let a = f.archive.as_ref();
    let retention = v
        .machine
        .as_ref()
        .and_then(|m| m.facts.as_ref()?.retention_days);
    let outcome = outcome_of(&v);
    let left = if outcome == Draft
        || a.is_some_and(|a| {
            a.unfinished == Some(true)
                || a.retention_at == Some(RetentionAnchor::NoAutomaticCleanup)
        }) {
        DaysLeft::Never
    } else if let Some((retention, a)) = retention.zip(a) {
        let now = i128::from(now.timestamp_millis());
        let elapsed = match a.retention_at {
            Some(RetentionAnchor::At(at)) => now - i128::from(at),
            _ => (now - i128::from(a.at)).max(0),
        };
        let days = i128::from(retention) - elapsed.div_euclid(DAY);
        i64::try_from(days).map_or(DaysLeft::Unknown, DaysLeft::Days)
    } else {
        DaysLeft::Unknown
    };
    let live = f.unexpected_changes == Some(true)
        || v.process() != Some(ProcessState::Stopped)
        || matches!(left, DaysLeft::Days(n) if n <= 0);
    let blocker = f.purge_blocker.clone().or_else(|| {
        live.then(|| purge_blocker(index, &v).map(str::to_owned))
            .flatten()
    });
    let displayed_blocker = blocker.as_ref().filter(|s| !s.is_empty());
    let group = if displayed_blocker.is_some() {
        Some(ArchiveGroup::Blocked)
    } else {
        match left {
            DaysLeft::Days(n) if n <= 3 => Some(ArchiveGroup::Soon),
            DaysLeft::Days(_) | DaysLeft::Never => Some(ArchiveGroup::Later),
            DaysLeft::Unknown => None,
        }
    };
    let status =
        displayed_blocker.map(|_| (if v.offline() { "Overdue" } else { "Needs you" }, "alert"));
    let percent = match left {
        DaysLeft::Never => Some(100),
        DaysLeft::Days(0) if retention == Some(0) => None,
        DaysLeft::Days(n) => {
            retention.map(|d| (n as f64 / d as f64 * 100.0).round().clamp(0.0, 100.0) as u8)
        }
        DaysLeft::Unknown => None,
    };
    let sub = if a.is_some_and(|a| a.stop_unconfirmed == Some(true)) {
        ARCHIVE_STOP_UNCONFIRMED.into()
    } else if let Some(why) = displayed_blocker {
        why.clone()
    } else {
        let when = f
            .done_at
            .and_then(|ms| now.timezone().timestamp_millis_opt(ms).single())
            .map_or_else(String::new, |t| format!(" {}", short_date(&t)));
        match outcome {
            Committed => format!(
                "Committed to {}{when}",
                f.integration
                    .as_ref()
                    .expect("commit outcome uses integration")
                    .target_branch
            ),
            Merged => format!(
                "Merged{when}{}",
                if f.integration
                    .as_ref()
                    .is_some_and(|i| i.method == IntegrationMethod::Pr)
                {
                    ", through a pull request"
                } else {
                    ""
                }
            ),
            External => "Done outside the app; not accepted or merged here".into(),
            AsIs => closed_as_is(&v),
            Cancel => format!("Cancelled{when}"),
            Unconfirmed => "The saved records still disagree".into(),
            Draft => "Archived as a draft; restore it to start work".into(),
            Unfinished => "Archived without finishing or checking the result".into(),
            Done => "Done".into(),
        }
    };
    let size = a.and_then(|a| a.size_mb.clone());
    let (outcome_text, outcome_tone) = outcome.words();
    ArchiveRow {
        view: v,
        group,
        left,
        percent,
        outcome,
        outcome_text,
        outcome_tone,
        sub,
        size,
        blocker,
        status,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveFilter {
    pub text: String,
    pub machine: Option<MachineId>,
    pub project: Option<ProjectId>,
    pub outcome: Option<ArchiveOutcome>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveView {
    pub total: usize,
    pub soon_total: usize,
    pub rows: Vec<ArchiveRow>,
}
impl ArchiveView {
    pub fn group(&self, group: ArchiveGroup) -> impl Iterator<Item = &ArchiveRow> {
        self.rows.iter().filter(move |r| r.group == Some(group))
    }
}
pub fn archive_view(
    index: &WorkspaceIndex,
    filter: &ArchiveFilter,
    now: &DateTime<impl TimeZone>,
) -> ArchiveView {
    let text = filter.text.trim().to_lowercase();
    let mut rows = Vec::new();
    let mut soon_total = 0;
    for (_, view) in index.archive.rows() {
        let row = archive_row(index, view.clone(), now);
        soon_total += usize::from(row.group == Some(ArchiveGroup::Soon));
        if filter
            .machine
            .as_ref()
            .is_none_or(|m| m == &view.key.project.machine_id)
            && filter
                .project
                .as_ref()
                .is_none_or(|p| p == &view.key.project.project_id)
            && filter.outcome.is_none_or(|o| o == row.outcome)
            && (text.is_empty() || view.title().to_lowercase().contains(&text))
        {
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| match (a.left, b.left) {
        (DaysLeft::Days(a), DaysLeft::Days(b)) => a.cmp(&b),
        (DaysLeft::Days(_), _) | (DaysLeft::Never, DaysLeft::Unknown) => Ordering::Less,
        (_, DaysLeft::Days(_)) | (DaysLeft::Unknown, DaysLeft::Never) => Ordering::Greater,
        _ => Ordering::Equal,
    });
    ArchiveView {
        total: index.archive.rows().len(),
        soon_total,
        rows,
    }
}
pub fn next_cleanup(machine: &Machine, now: DateTime<Utc>) -> String {
    if machine.connection.state != ConnectionState::Connected {
        format!("{} is offline. It cleans up at its next run", machine.name)
    } else {
        format!(
            "Next cleanup {} at 03:00 on {}",
            if now.hour() < 3 { "today" } else { "tonight" },
            machine.name
        )
    }
}

impl ArchiveView {
    pub fn reconcile(
        &self,
        rows: &mut crate::diff::KeyedRows<TaskKey, ArchiveRow>,
    ) -> crate::diff::ChangeSet<TaskKey, ArchiveRow> {
        super::reconcile_rows(rows, self.rows.iter().cloned(), |r| r.view.key.clone())
            .expect("archive index keys are unique")
    }
}
