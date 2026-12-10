//! Home as the shell's page shows it (home.tsx `Home`): the Needs you lines of the
//! shell's machine (the shared selectors' `home_view` attention list, the inbox
//! rows) and its project lines, with the webview's words, marks and ages.
//!
//! Each line has a key the page reports back when it is opened; [`HomeModel::route`]
//! turns that key into the address it opens: a task's Conversation, a sprint's
//! planning, or a project's board. Needs you shows at most twelve lines, as the
//! webview does.

use super::{client::ClientIndex, sidebar};
use workspace_client_core::{
    model::QueueState,
    nav::router::Route,
    store::selectors::{sprint_title, ColumnId, InboxKey, InboxRow},
    views::board::card_age,
};
use workspace_slint_ui::{HomeNeed, HomeProject, HomeState, HomeView, StatusKind};

/// Needs you shows at most this many lines (`NEEDS_LIMIT` in home.tsx).
pub const NEEDS_LIMIT: usize = 12;
/// The Needs you loading line (`EmptyUntilRead` in home.tsx).
pub const LOADING: &str = "Loading what waits on you…";
/// The empty Needs you line.
pub const NOTHING_NEEDS_YOU: &str = "Nothing needs you on this machine.";

/// The page's view and lines, and the address each line opens (by line key).
#[derive(Clone, Debug, PartialEq)]
pub struct HomeModel {
    pub view: HomeView,
    pub needs: Vec<HomeNeed>,
    pub projects: Vec<HomeProject>,
    routes: Vec<(String, Route)>,
}

impl HomeModel {
    /// The address the line `key` opens.
    pub fn route(&self, key: &str) -> Option<&Route> {
        self.routes
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, route)| route)
    }
}

/// The mark and tone of a Needs you line's kind (`decisionOf` and `attentionOf` in
/// selectors.ts). The shell has no pause, shield or x-circle marks: a pause draws the
/// circle and the other two the alert mark.
pub fn kind_face(kind: &str, column: Option<ColumnId>) -> (&'static str, StatusKind) {
    match kind {
        "Question" => ("question", StatusKind::Warning),
        "Permission" | "Verification" => ("alert", StatusKind::Warning),
        // The webview's stopped run waiting on the owner (`pause`, `st-bad`).
        "Decision" => ("circle", StatusKind::Danger),
        "Conflict" | "Failed" | "Planning failed" => ("alert", StatusKind::Danger),
        "Cancelled" => ("alert", StatusKind::Idle),
        "Paused" => ("circle", StatusKind::Idle),
        "Review" => ("eye", StatusKind::Warning),
        // A finished task waiting to merge reads as ready; an owner integration hold
        // elsewhere waits on the owner.
        "Finish" if column == Some(ColumnId::Merge) => ("merge", StatusKind::Okay),
        "Finish" => ("merge", StatusKind::Warning),
        "Planning" => ("layers", StatusKind::Warning),
        _ => ("circle", StatusKind::Warning),
    }
}

/// How long a line has waited (`waiting 5m` in Needs you) or how long ago it changed
/// (`5m ago`, `just now`), or nothing when the time is not known.
pub fn waiting(at: Option<i64>, needs: bool, now: i64) -> String {
    let age = card_age(at, now);
    if age.is_empty() {
        return age;
    }
    if needs {
        format!("waiting {age}")
    } else if age == "now" {
        "just now".into()
    } else {
        format!("{age} ago")
    }
}

/// The last activity of a project (`Just now`, `5m ago`), or nothing.
fn activity(at: Option<i64>, now: i64) -> String {
    match card_age(at, now).as_str() {
        "" => String::new(),
        "now" => "Just now".into(),
        age => format!("{age} ago"),
    }
}

fn count(n: usize) -> String {
    if n > 0 {
        n.to_string()
    } else {
        String::new()
    }
}

fn need(client: &ClientIndex, row: &InboxRow, now: i64) -> (HomeNeed, Route) {
    let machine = client.machine_id().as_str();
    match &row.key {
        InboxKey::Task(key) => {
            let view = client.task(key.task_id.as_str());
            let column = view.map(|view| view.column);
            let (icon, tone) = kind_face(row.kind, column);
            let at = view.and_then(|view| view.at);
            let id = key.task_id.as_str();
            (
                HomeNeed {
                    key: format!("t:{id}").into(),
                    kind: row.kind.into(),
                    icon: icon.into(),
                    tone,
                    ask: row.ask.as_str().into(),
                    place: row.where_.as_str().into(),
                    age: waiting(at, column == Some(ColumnId::Needs), now).into(),
                },
                sidebar::task_route(machine, id),
            )
        }
        InboxKey::Sprint(key) => {
            let (icon, tone) = kind_face(row.kind, None);
            let project = key.project.project_id.as_str();
            let sprint = key.sprint_id.as_str();
            (
                HomeNeed {
                    key: format!("s:{project}/{sprint}").into(),
                    kind: row.kind.into(),
                    icon: icon.into(),
                    tone,
                    ask: row.ask.as_str().into(),
                    place: row.where_.as_str().into(),
                    age: Default::default(),
                },
                sidebar::sprint_route(machine, project, sprint, false),
            )
        }
    }
}

/// Home of the shell's machine at `now` (milliseconds, for the ages). Needs you is
/// loading until every board of the machine is read (or nothing more will arrive).
pub fn home(client: &ClientIndex, now: i64) -> HomeModel {
    let home = client.home();
    let mut routes = Vec::new();
    let mut needs = Vec::new();
    for row in home.attention.iter().take(NEEDS_LIMIT) {
        let (line, route) = need(client, row, now);
        routes.push((line.key.to_string(), route));
        needs.push(line);
    }
    let machine = client.machine_id().as_str();
    let projects: Vec<HomeProject> = home
        .projects
        .iter()
        .enumerate()
        .map(|(n, summary)| {
            let id = summary.project.id.as_str();
            let key = format!("p:{id}");
            routes.push((key.clone(), sidebar::project_route(machine, id)));
            let (tile, tile_index) = sidebar::tile(&summary.project.name, n);
            let of = |column| summary.counts.get(&column).copied().unwrap_or(0);
            let (working, waiting, review) = (
                of(ColumnId::Work),
                of(ColumnId::Needs),
                of(ColumnId::Review),
            );
            let running: Vec<&str> = summary
                .sprints
                .iter()
                .filter(|sprint| {
                    sprint.queue_state != QueueState::Complete && sprint.archived_at.is_none()
                })
                .map(|sprint| sprint_title(sprint))
                .collect();
            let sprints = match running.as_slice() {
                [] => String::new(),
                [one] => (*one).to_owned(),
                [first, rest @ ..] => format!("{first} +{}", rest.len()),
            };
            let worktrees = if summary.worktrees > 0 {
                format!("{} active", summary.worktrees)
            } else {
                String::new()
            };
            let spoken = format!("{working} working, {waiting} need you, {review} in review");
            HomeProject {
                key: key.into(),
                name: summary.project.name.as_str().into(),
                tile: tile.into(),
                tile_index: tile_index as i32,
                working: count(working).into(),
                needs: count(waiting).into(),
                review: count(review).into(),
                sprints: sprints.into(),
                worktrees: worktrees.into(),
                activity: activity(summary.at, now).into(),
                spoken: spoken.into(),
            }
        })
        .collect();
    HomeModel {
        view: HomeView {
            state: if client.loaded() && client.settled() {
                HomeState::Ready
            } else {
                HomeState::Loading
            },
            needs_count: home.attention.len() as i32,
            project_count: projects.len() as i32,
            empty_message: NOTHING_NEEDS_YOU.into(),
            loading_label: LOADING.into(),
        },
        needs,
        projects,
        routes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::seed;
    use workspace_client_core::nav::router::href_of;

    fn seeded() -> ClientIndex {
        let mut client = ClientIndex::new("local", None);
        for event in seed::demo().events() {
            client.accept(&event);
        }
        client
    }

    #[test]
    fn needs_you_lists_what_waits_in_the_inbox_order_with_its_marks() {
        let model = home(&seeded(), 0);
        assert_eq!(model.view.state, HomeState::Ready);
        let lines: Vec<_> = model
            .needs
            .iter()
            .map(|need| {
                (
                    need.key.to_string(),
                    need.kind.to_string(),
                    need.icon.to_string(),
                    need.tone,
                )
            })
            .collect();
        // The board read carries no decision record for t3 (its question arrives with
        // the conversation), so the shared selectors read it as a Decision.
        assert_eq!(
            lines,
            [
                (
                    "t:t3".into(),
                    "Decision".into(),
                    "circle".into(),
                    StatusKind::Danger
                ),
                (
                    "t:t5".into(),
                    "Review".into(),
                    "eye".into(),
                    StatusKind::Warning
                ),
            ]
        );
        assert!(!model.needs[0].ask.is_empty(), "what the task waits for");
        assert_eq!(model.needs[0].place, "Alpha / Answer the schema question");
        assert_eq!(model.view.needs_count, 2);
        assert_eq!(
            model.route("t:t3").map(href_of).as_deref(),
            Some("/m/local/t/t3"),
            "a line opens its task's Conversation"
        );
    }

    #[test]
    fn project_lines_count_working_waiting_and_review_and_open_the_board() {
        let model = home(&seeded(), 0);
        let rows: Vec<_> = model
            .projects
            .iter()
            .map(|p| {
                (
                    p.name.to_string(),
                    p.working.to_string(),
                    p.needs.to_string(),
                    p.review.to_string(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("Alpha".into(), "2".into(), "1".into(), String::new()),
                ("Beta".into(), String::new(), String::new(), "1".into()),
            ]
        );
        assert_eq!(model.projects[0].sprints, "Native shell");
        assert_eq!(model.projects[0].tile, "A");
        assert_eq!(model.projects[1].tile_index, 1);
        assert_eq!(
            model.projects[0].spoken,
            "2 working, 1 need you, 0 in review"
        );
        let alpha = model.route("p:alpha").expect("the project's address");
        assert!(matches!(alpha, Route::Project { project, .. } if project == "alpha"));
    }

    #[test]
    fn needs_you_loads_until_the_boards_are_read_and_says_when_nothing_waits() {
        let empty = home(&ClientIndex::new("local", None), 0);
        assert_eq!(empty.view.state, HomeState::Loading);
        assert!(empty.needs.is_empty() && empty.projects.is_empty());

        let mut seed = seed::demo();
        seed.boards[0].1.retain(|task| task.id.as_str() != "t3");
        seed.boards[1].1.clear();
        let mut client = ClientIndex::new("local", None);
        for event in seed.events() {
            client.accept(&event);
        }
        let model = home(&client, 0);
        assert_eq!(model.view.state, HomeState::Ready);
        assert!(model.needs.is_empty());
        assert_eq!(model.view.empty_message, NOTHING_NEEDS_YOU);
    }

    #[test]
    fn ages_read_waiting_ago_and_just_now() {
        let minute = 60_000;
        assert_eq!(waiting(Some(0), true, 5 * minute), "waiting 5m");
        assert_eq!(waiting(Some(0), false, 5 * minute), "5m ago");
        assert_eq!(waiting(Some(0), false, 1000), "just now");
        assert_eq!(waiting(None, true, 0), "");
        assert_eq!(activity(Some(0), 2 * 3_600_000), "2h ago");
        assert_eq!(activity(Some(0), 0), "Just now");
    }

    #[test]
    fn kinds_take_the_webview_marks_and_tones() {
        assert_eq!(
            kind_face("Conflict", Some(ColumnId::Needs)),
            ("alert", StatusKind::Danger)
        );
        assert_eq!(
            kind_face("Finish", Some(ColumnId::Merge)),
            ("merge", StatusKind::Okay)
        );
        assert_eq!(
            kind_face("Finish", Some(ColumnId::Needs)),
            ("merge", StatusKind::Warning)
        );
        assert_eq!(kind_face("Planning", None), ("layers", StatusKind::Warning));
        assert_eq!(
            kind_face("Paused", Some(ColumnId::Needs)),
            ("circle", StatusKind::Idle)
        );
    }
}
