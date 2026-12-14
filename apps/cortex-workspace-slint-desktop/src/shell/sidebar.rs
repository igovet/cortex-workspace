//! The sidebar's list (`Sidebar`, `ProjectRow`, `SideRows` in frame.tsx), without Slint.
//!
//! Pinned tasks come first, then the Projects / Active work switch and the project tree:
//! each project row with its tile, and under an open project the rows the shared
//! selectors choose (`side_rows`): tasks that ask first, then sprints with their own
//! tasks nested under them, then the other live tasks, and "All N". Unseen changes mark
//! their row; a folded project speaks for the changes of its rows. Until every board was
//! read the list is one loading row, so rows never appear project by project.

use super::client::ClientIndex;
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};
use workspace_client_core::{
    model::{ProjectKey, QueueState, SprintKey, SprintPlanning, TaskStatus},
    nav::router::{Route, Scope},
    persist::{prefs::Preferences, storage::Storage},
    store::{
        selectors::{awaits_owner, side_rows, side_word, sprint_title, SideKeep, SideRow},
        ColumnId, ProjectSummary, TaskView,
    },
};

pub const VIEW_KEY: &str = "cw.ws.sidebarView";
pub const SORT_KEY: &str = "cw.ws.sort";
pub const PINS_KEY: &str = "cw.ws.pins";
pub const EXPANDED_KEY: &str = "cw.ws.expanded";

pub const LOADING: &str = "Loading projects and tasks…";
pub const NO_ACTIVE: &str = "No active work on this machine.";
pub const NO_PROJECTS: &str = "No projects on this machine.";
pub const NOT_LOADED: &str = "Not loaded yet.";

/// Projects or Active work (`cw.ws.sidebarView`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidebarView {
    #[default]
    Projects,
    Active,
}

impl SidebarView {
    pub fn id(self) -> &'static str {
        match self {
            Self::Projects => "projects",
            Self::Active => "active",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "projects" => Some(Self::Projects),
            "active" => Some(Self::Active),
            _ => None,
        }
    }
}

/// The project order (`cw.ws.sort`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProjectSort {
    #[default]
    Default,
    Name,
    Activity,
}

/// The sidebar's remembered choices, read from the user's preferences with the
/// webview's validation: an invalid stored value is the default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SidebarPrefs {
    pub view: SidebarView,
    pub sort: ProjectSort,
    pub pins: Vec<String>,
    pub expanded: BTreeMap<String, bool>,
}

impl SidebarPrefs {
    pub fn read<S: Storage>(prefs: &Preferences<S>) -> Self {
        let view = prefs
            .get(VIEW_KEY)
            .as_str()
            .and_then(SidebarView::from_id)
            .unwrap_or_default();
        let sort = match prefs.get(SORT_KEY).as_str() {
            Some("name") => ProjectSort::Name,
            Some("activity") => ProjectSort::Activity,
            _ => ProjectSort::Default,
        };
        let pins = match prefs.get(PINS_KEY) {
            Value::Array(items) if items.iter().all(Value::is_string) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        };
        let expanded = match prefs.get(EXPANDED_KEY) {
            Value::Object(map) => map
                .iter()
                .filter_map(|(id, open)| open.as_bool().map(|open| (id.clone(), open)))
                .collect(),
            _ => BTreeMap::new(),
        };
        Self {
            view,
            sort,
            pins,
            expanded,
        }
    }

    pub fn expanded_value(&self) -> Value {
        json!(self.expanded)
    }
}

/// The kind of one sidebar row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideKind {
    /// The list is not read yet (a skeleton with words).
    Loading,
    /// A section heading (`.sb-h`, "Pinned").
    Heading,
    Pinned,
    /// The Projects / Active work switch (`.sb-view-head`).
    ViewHead,
    /// The words of an empty list (`.ws-side-empty`).
    Empty,
    Project,
    Sprint,
    Task,
    /// "All N" under an open project.
    All,
    /// A Settings page link (`.nav.snav`; `nested` for an Orchestration page); its `id`
    /// is the address it opens.
    Setting,
    /// The Settings sidebar's machine line (`.ws-set-machine`).
    Machine,
}

/// One sidebar row, as the window draws it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideItem {
    pub kind: SideKind,
    /// The project (or task, for a pinned row) the row is about.
    pub project: String,
    /// The task or sprint id of a task or sprint row.
    pub id: String,
    pub title: String,
    /// What a screen reader says for the row.
    pub spoken: String,
    /// The status word (`.sig`); a task row keeps it for screen readers only.
    pub word: String,
    /// The word and mark use the attention colour.
    pub warn: bool,
    pub working: bool,
    pub current: bool,
    pub unseen: bool,
    /// A task listed under its sprint.
    pub nested: bool,
    /// A project row whose tasks are shown.
    pub expanded: bool,
    /// A project row that has rows to show.
    pub expandable: bool,
    /// The project tile's letter and colour (`t1`..`t9`, 0-based).
    pub tile: String,
    pub tile_index: usize,
    /// The row's mark (`pin`, `layers`, a column icon).
    pub icon: &'static str,
    /// The mark's status colour (`st-ok`, `st-run`, ...; empty for the row's ink).
    pub tone: &'static str,
    /// A flat Active work row's caption line (`.sb-row-meta`): its project.
    pub caption: String,
    /// A project row's signal (`.proj .sig`): the count of a badge, or the plain words
    /// ("Offline") when `badge_icon` is empty; empty for none.
    pub badge: String,
    pub badge_icon: &'static str,
    /// The signal's colour (`st-bad`, `st-warn`, `question` for the accent, `muted`).
    pub badge_tone: &'static str,
}

impl SideItem {
    fn new(kind: SideKind, title: impl Into<String>) -> Self {
        let title = title.into();
        Self {
            kind,
            project: String::new(),
            id: String::new(),
            spoken: title.clone(),
            title,
            word: String::new(),
            warn: false,
            working: false,
            current: false,
            unseen: false,
            nested: false,
            expanded: false,
            expandable: false,
            tile: String::new(),
            tile_index: 0,
            icon: "",
            tone: "",
            caption: String::new(),
            badge: String::new(),
            badge_icon: "",
            badge_tone: "",
        }
    }
}

/// A project's signal (`signal` in selectors.ts `summaries`): Offline, else the first of
/// its conflicts, the tasks that need the owner, those in review and those ready to
/// finish, as a badge with an icon and a count. Returns (words, count, icon, tone).
pub fn project_signal(
    summary: &ProjectSummary,
) -> Option<(&'static str, usize, &'static str, &'static str)> {
    if summary.offline {
        return Some(("Offline", 0, "", "muted"));
    }
    let active: Vec<&Arc<TaskView>> = summary
        .views
        .iter()
        .filter(|view| view.column != ColumnId::Archive)
        .collect();
    let conflicts = active
        .iter()
        .filter(|view| {
            view.presentation().conflict.is_some_and(|conflict| {
                conflict != workspace_client_core::model::ConflictState::None
            })
        })
        .count();
    // `needsOwnerInSidebar`.
    let needs_owner = active
        .iter()
        .filter(|view| {
            !view.unknown
                && view.column == ColumnId::Needs
                && !matches!(
                    view.task.status,
                    Some(TaskStatus::Draft | TaskStatus::Done | TaskStatus::Paused)
                )
        })
        .count();
    let column = |id: ColumnId| active.iter().filter(|view| view.column == id).count();
    let (review, merge) = (column(ColumnId::Review), column(ColumnId::Merge));
    if conflicts > 0 {
        let words = if conflicts == 1 {
            "Conflict"
        } else {
            "Conflicts"
        };
        Some((words, conflicts, "alert", "st-bad"))
    } else if needs_owner > 0 {
        Some(("Needs you", needs_owner, "question", "question"))
    } else if review > 0 {
        Some(("In review", review, "eye", "st-warn"))
    } else if merge > 0 {
        Some(("Ready to finish", merge, "merge", "st-warn"))
    } else {
        None
    }
}

/// The active tree (`activeProject` in selectors.ts): confirmed ongoing work and
/// outstanding owner actions, with only the sprints those tasks belong to.
pub fn active_project(summary: &ProjectSummary) -> Option<ProjectSummary> {
    let views: Vec<Arc<TaskView>> = summary
        .views
        .iter()
        .filter(|view| {
            let status = view.task.status;
            if view.unknown
                || view.column == ColumnId::Archive
                || view.column.finished()
                || matches!(status, Some(TaskStatus::Draft | TaskStatus::Done))
            {
                return false;
            }
            if awaits_owner(view)
                || view
                    .owner_hold
                    .as_ref()
                    .is_some_and(|hold| hold.needs_owner)
                || view.owner_decision.is_some()
                || view.presentation().conflict.is_some_and(|conflict| {
                    conflict != workspace_client_core::model::ConflictState::None
                })
            {
                return true;
            }
            if matches!(status, Some(TaskStatus::Failed | TaskStatus::Cancelled)) {
                return view.owner_hold.is_some();
            }
            status == Some(TaskStatus::Paused)
                || matches!(
                    view.column,
                    ColumnId::Work | ColumnId::Review | ColumnId::Merge
                )
        })
        .cloned()
        .collect();
    if views.is_empty() {
        return None;
    }
    let parents: Vec<_> = views
        .iter()
        .filter_map(|view| view.sprint.as_ref().map(|sprint| sprint.id.clone()))
        .collect();
    Some(ProjectSummary {
        views,
        sprints: summary
            .sprints
            .iter()
            .filter(|sprint| parents.contains(&sprint.id))
            .cloned()
            .collect(),
        ..summary.clone()
    })
}

/// The project tile (`tile` in frame.tsx): the name's first letter and one of nine colours.
pub fn tile(name: &str, n: usize) -> (String, usize) {
    let letter = name
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".into());
    (letter, n % 9)
}

fn route_machine_is(route: &Route, machine: &str) -> bool {
    match route {
        Route::Project { machine: m, .. }
        | Route::Sprint { machine: m, .. }
        | Route::Task { machine: m, .. } => m == machine,
        _ => false,
    }
}

/// The address a sprint row opens (`sprintRoute`): a created sprint's board, otherwise
/// its planning.
pub fn sprint_route(machine: &str, project: &str, sprint: &str, created: bool) -> Route {
    if created {
        Route::Project {
            machine: machine.into(),
            project: project.into(),
            view: Some("board".into()),
            scope: Scope::Sprint(sprint.into()),
            checkout: None,
            spot: Default::default(),
        }
    } else {
        Route::Sprint {
            machine: machine.into(),
            project: project.into(),
            sprint: sprint.into(),
            tab: "planning".into(),
            worker: None,
        }
    }
}

pub fn project_route(machine: &str, project: &str) -> Route {
    Route::Project {
        machine: machine.into(),
        project: project.into(),
        view: Some("board".into()),
        scope: Scope::All,
        checkout: None,
        spot: Default::default(),
    }
}

pub fn task_route(machine: &str, task: &str) -> Route {
    Route::Task {
        machine: machine.into(),
        task: task.into(),
        tab: None,
        worker: None,
        live: false,
        sub: None,
        spot: Default::default(),
    }
}

/// The address a row opens, if it opens one.
pub fn item_route(item: &SideItem, machine: &str, client: &ClientIndex) -> Option<Route> {
    match item.kind {
        SideKind::Project | SideKind::All => Some(project_route(machine, &item.project)),
        SideKind::Task | SideKind::Pinned => Some(task_route(machine, &item.id)),
        SideKind::Setting => {
            let (path, search) = super::nav::split_href(&item.id);
            Some(workspace_client_core::nav::router::parse_route(
                path, search,
            ))
        }
        SideKind::Sprint => {
            let created = client
                .projects()
                .iter()
                .find(|summary| summary.project.id.as_str() == item.project)
                .and_then(|summary| {
                    summary
                        .sprints
                        .iter()
                        .find(|s| s.id.as_str() == item.id)
                        .cloned()
                })
                .is_none_or(|sprint| sprint.planning == SprintPlanning::Created);
            Some(sprint_route(machine, &item.project, &item.id, created))
        }
        _ => None,
    }
}

/// The row's mark (TaskRow in frame.tsx): the working dot while the shown word is
/// Working; on Active work the kind of decision waiting on the owner; otherwise
/// `rowIcon`: the task's fact icon, else its column's (selectors.ts `COLUMNS`).
fn icon_of(view: &TaskView, working: bool, needs_you: bool) -> &'static str {
    if working {
        return "working";
    }
    if needs_you {
        if let Some(decision) = view.owner_decision.as_ref() {
            return match decision {
                workspace_client_core::model::Decision::Permission(_) => "shield",
                workspace_client_core::model::Decision::Question(_) => "question",
            };
        }
    }
    if !view.fact.icon.is_empty() {
        return view.fact.icon;
    }
    match view.column {
        ColumnId::Needs => "question",
        ColumnId::Todo => "circle",
        ColumnId::Work => "loader",
        ColumnId::Review => "eye",
        ColumnId::Merge => "merge",
        ColumnId::Done => "check-circle",
        ColumnId::ClosedUnverified => "alert",
        ColumnId::Archive => "archive",
    }
}

fn task_item(
    view: &TaskView,
    nested: bool,
    needs_you: bool,
    client: &ClientIndex,
    route: &Route,
) -> SideItem {
    let word = if needs_you {
        "Needs you"
    } else {
        side_word(view)
    }
    .to_owned();
    let working = word == "Working";
    let warn = needs_you || awaits_owner(view);
    let unseen = client.unseen(&view.key.project, &format!("t:{}", view.key.task_id));
    let mut spoken = vec![view.title().to_owned(), word.clone()];
    if unseen {
        spoken.push("new update".into());
    }
    let current = matches!(route, Route::Task { task, .. } if task == view.key.task_id.as_str())
        && route_machine_is(route, view.key.project.machine_id.as_str());
    SideItem {
        project: view.key.project.project_id.to_string(),
        id: view.key.task_id.to_string(),
        spoken: spoken.join(" — "),
        word,
        warn,
        working,
        current,
        unseen,
        nested,
        icon: icon_of(view, working, needs_you),
        tone: view.fact.tone,
        ..SideItem::new(SideKind::Task, view.title())
    }
}

/// The Settings sidebar (SettingsNav in frame.tsx, below Back to workspace): App and
/// its sections, Machines with All machines and this machine's line, then the machine's
/// sections with the Orchestration pages under Orchestration. Each link's `id` is the
/// address it opens; the current one is marked as the webview marks it.
pub fn settings_nav(
    route: &Route,
    machine: &str,
    name: &str,
    connected: bool,
    machines: usize,
) -> Vec<SideItem> {
    use workspace_client_core::nav::router::{href_of, orchestration_section};
    let (on_section, on_page) = match route {
        Route::Settings { section, page, .. } => (section.as_str(), page.is_some()),
        _ => ("", false),
    };
    let on_orchestration = orchestration_section(route, false);
    let settings = |machine: Option<&str>, section: &str, page: Option<&str>| {
        href_of(&Route::Settings {
            machine: machine.map(str::to_owned),
            section: section.into(),
            page: page.map(str::to_owned),
            server: None,
            tab: None,
        })
    };
    let link = |title: &str, icon: &'static str, href: String, current: bool| SideItem {
        id: href,
        icon,
        current,
        ..SideItem::new(SideKind::Setting, title)
    };
    let section = |id: &str, title: &str, icon: &'static str, machine: Option<&str>| {
        link(
            title,
            icon,
            settings(machine, id, None),
            on_section == id && !on_page && id != "orchestration",
        )
    };
    let mut items = vec![SideItem::new(SideKind::Heading, "App")];
    for (id, title, icon) in [
        ("appearance", "Appearance", "palette"),
        ("voice", "Voice input", "mic"),
        ("updates", "Updates", "download"),
        ("shortcuts", "Shortcuts", "keyboard"),
    ] {
        items.push(section(id, title, icon, None));
    }
    items.push(SideItem::new(SideKind::Heading, "Machines"));
    items.push(SideItem {
        word: machines.to_string(),
        ..section("machines", "All machines", "server", None)
    });
    let state = if connected { "Connected" } else { "Offline" };
    items.push(SideItem {
        spoken: format!("Settings for {name}, {state}"),
        word: state.into(),
        working: connected,
        ..SideItem::new(SideKind::Machine, name)
    });
    for (id, title, icon) in [
        ("overview", "Overview", "laptop"),
        ("orchestration", "Orchestration", "sliders"),
        ("worktrees", "Worktrees", "branch"),
        ("storage", "Storage and archive", "database"),
        ("diagnostics", "Diagnostics", "activity"),
        ("remote", "Remote access", "cloud"),
    ] {
        items.push(section(id, title, icon, Some(machine)));
        if id != "orchestration" {
            continue;
        }
        for (page, title) in [
            ("defaults", "Defaults"),
            ("coordinator", "Coordinator models"),
            ("models", "Models"),
            ("engines", "Engines and models"),
            ("ceiling", "Project ceiling"),
            ("routing", "Routing"),
            ("auxiliary", "Auxiliary models"),
            ("availability", "Availability"),
            ("profiles", "Profiles"),
            ("tools", "MCP servers"),
            ("connections", "Connections"),
        ] {
            let href = if page == "connections" {
                settings(Some(machine), "connections", None)
            } else {
                settings(Some(machine), "orchestration", Some(page))
            };
            items.push(SideItem {
                nested: true,
                ..link(title, "", href, on_orchestration == Some(page))
            });
        }
    }
    items
}

fn sprint_item(
    summary: &ProjectSummary,
    sprint: &workspace_client_core::model::Sprint,
    members_unseen: bool,
    client: &ClientIndex,
    route: &Route,
) -> SideItem {
    let key = ProjectKey {
        machine_id: client.machine_id().clone(),
        project_id: summary.project.id.clone(),
    };
    let deleting = summary
        .planning_facts
        .get(&sprint.id)
        .is_some_and(|facts| facts.deletion_pending);
    let progress = !deleting && sprint.planning == SprintPlanning::Created;
    let asks = sprint.planning == SprintPlanning::Question;
    let word = if progress {
        let total = sprint.task_ids.len();
        let done = sprint
            .task_ids
            .iter()
            .filter(|id| {
                summary
                    .views
                    .iter()
                    .any(|view| &view.key.task_id == *id && view.column == ColumnId::Done)
            })
            .count();
        format!("Done {done} of {total}")
    } else if deleting {
        "Deleting".into()
    } else if asks {
        "Needs you".into()
    } else if sprint.planning == SprintPlanning::Ready {
        "Plan ready".into()
    } else {
        "Planning".into()
    };
    let own = client.unseen(&key, &format!("s:{}", sprint.id));
    let title = format!("Sprint: {}", sprint_title(sprint));
    let mut spoken = vec![title.clone(), word.clone()];
    if own {
        spoken.push("new update".into());
    } else if members_unseen {
        spoken.push("new update in its tasks".into());
    }
    let current = route_machine_is(route, key.machine_id.as_str())
        && match route {
            Route::Sprint {
                project,
                sprint: id,
                ..
            } => project == summary.project.id.as_str() && id == sprint.id.as_str(),
            Route::Project {
                project,
                scope: Scope::Sprint(id),
                ..
            } => project == summary.project.id.as_str() && id == sprint.id.as_str(),
            _ => false,
        };
    SideItem {
        project: summary.project.id.to_string(),
        id: sprint.id.to_string(),
        spoken: spoken.join(" — "),
        word,
        warn: deleting || asks,
        current,
        unseen: own || members_unseen,
        icon: "layers",
        ..SideItem::new(SideKind::Sprint, title)
    }
}

/// The rows of one project and, when it is open, its tree.
fn project_items(
    out: &mut Vec<SideItem>,
    summary: &ProjectSummary,
    n: usize,
    total: usize,
    open_by_default: bool,
    active: bool,
    client: &ClientIndex,
    prefs: &SidebarPrefs,
    route: &Route,
) {
    let key = ProjectKey {
        machine_id: client.machine_id().clone(),
        project_id: summary.project.id.clone(),
    };
    let keep: Option<&dyn SideKeep> = if active { None } else { Some(client.keep()) };
    let rows = side_rows(summary, keep, if active { usize::MAX } else { 5 });
    let has_live = !rows.is_empty();
    let id = summary.project.id.as_str();
    let open = prefs.expanded.get(id).copied().unwrap_or(open_by_default);
    // The project row speaks for the changes whose own rows are not on view.
    let listed_task = |task: &str| {
        open && rows.iter().any(
            |row| matches!(row, SideRow::Task { view, .. } if view.key.task_id.as_str() == task),
        )
    };
    let listed_sprint = |sprint: &str| {
        open && rows
            .iter()
            .any(|row| matches!(row, SideRow::Sprint(s) if s.id.as_str() == sprint))
    };
    let cue = summary.views.iter().any(|view| {
        !listed_task(view.key.task_id.as_str())
            && !view
                .sprint
                .as_ref()
                .is_some_and(|s| listed_sprint(s.id.as_str()))
            && client.unseen(&key, &format!("t:{}", view.key.task_id))
    }) || summary.sprints.iter().any(|sprint| {
        !listed_sprint(sprint.id.as_str()) && client.unseen(&key, &format!("s:{}", sprint.id))
    });
    let current = route_machine_is(route, key.machine_id.as_str())
        && matches!(route, Route::Project { project, scope, .. }
            if project == id && !matches!(scope, Scope::Sprint(_)));
    let (letter, colour) = tile(&summary.project.name, n);
    let mut spoken = vec![summary.project.name.clone()];
    let signal = project_signal(summary);
    if let Some((words, count, icon, _)) = signal {
        spoken.push(if icon.is_empty() {
            words.to_owned()
        } else {
            format!("{words} {count}")
        });
    }
    if cue {
        spoken.push("new updates".into());
    }
    let (badge, badge_icon, badge_tone) = match signal {
        Some((words, _, "", tone)) => (words.to_owned(), "", tone),
        Some((_, count, icon, tone)) => (count.to_string(), icon, tone),
        None => (String::new(), "", ""),
    };
    out.push(SideItem {
        project: id.into(),
        spoken: spoken.join(", "),
        current,
        unseen: cue,
        expanded: open && has_live,
        expandable: has_live,
        tile: letter,
        tile_index: colour,
        badge,
        badge_icon,
        badge_tone,
        ..SideItem::new(SideKind::Project, summary.project.name.clone())
    });
    if !(open && has_live) {
        return;
    }
    let listed: Vec<&str> = rows
        .iter()
        .filter_map(|row| match row {
            SideRow::Task { view, .. } => Some(view.key.task_id.as_str()),
            SideRow::Sprint(_) => None,
        })
        .collect();
    for row in &rows {
        match row {
            SideRow::Task { view, child } => out.push(task_item(
                view,
                *child,
                active && view.owner_decision.is_some(),
                client,
                route,
            )),
            SideRow::Sprint(sprint) => {
                let members = sprint.task_ids.iter().any(|task| {
                    !listed.contains(&task.as_str()) && client.unseen(&key, &format!("m:{task}"))
                });
                out.push(sprint_item(summary, sprint, members, client, route));
            }
        }
    }
    if total > 1 {
        out.push(SideItem {
            project: id.into(),
            spoken: format!("All {total} tasks of {}", summary.project.name),
            ..SideItem::new(SideKind::All, format!("All {total}"))
        });
    }
}

/// The sidebar's rows below its destinations.
pub fn sidebar(client: &ClientIndex, route: &Route, prefs: &SidebarPrefs) -> Vec<SideItem> {
    if !client.settled() {
        return vec![SideItem::new(SideKind::Loading, LOADING)];
    }
    let mut out = Vec::new();
    let pinned: Vec<_> = prefs.pins.iter().filter_map(|id| client.task(id)).collect();
    if !pinned.is_empty() {
        out.push(SideItem::new(SideKind::Heading, "Pinned"));
        for view in pinned {
            let unseen = client.unseen(&view.key.project, &format!("t:{}", view.key.task_id));
            let mut spoken = vec![view.title().to_owned()];
            if unseen {
                spoken.push("new update".into());
            }
            out.push(SideItem {
                project: view.key.project.project_id.to_string(),
                id: view.key.task_id.to_string(),
                spoken: spoken.join(", "),
                unseen,
                current: matches!(route, Route::Task { task, .. } if task == view.key.task_id.as_str()),
                icon: "pin",
                ..SideItem::new(SideKind::Pinned, view.title())
            });
        }
    }
    let active = prefs.view == SidebarView::Active;
    out.push(SideItem::new(
        SideKind::ViewHead,
        if active { "Active work" } else { "Projects" },
    ));
    let mut projects: Vec<Arc<ProjectSummary>> = client.projects();
    match prefs.sort {
        ProjectSort::Default => {}
        ProjectSort::Name => projects.sort_by(|a, b| a.project.name.cmp(&b.project.name)),
        ProjectSort::Activity => {
            projects.sort_by(|a, b| b.at.unwrap_or(-1).cmp(&a.at.unwrap_or(-1)))
        }
    }
    // Active work lists its tasks flat (`activeTasks`): the newest first, each with its
    // project as a caption under the title.
    if active {
        let mut flat: Vec<Arc<TaskView>> = projects
            .iter()
            .filter_map(|summary| active_project(summary))
            .flat_map(|tree| tree.views)
            .collect();
        flat.sort_by(|a, b| b.at.unwrap_or(-1).cmp(&a.at.unwrap_or(-1)));
        if flat.is_empty() {
            out.push(SideItem::new(SideKind::Empty, NO_ACTIVE));
        }
        for view in &flat {
            out.push(SideItem {
                caption: view.project.name.clone(),
                ..task_item(view, false, view.owner_decision.is_some(), client, route)
            });
        }
        return out;
    }
    let shown: Vec<(Arc<ProjectSummary>, ProjectSummary)> = projects
        .into_iter()
        .map(|summary| {
            let tree = summary.as_ref().clone();
            (summary, tree)
        })
        .collect();
    if shown.is_empty() {
        out.push(SideItem::new(
            SideKind::Empty,
            if client.loaded() {
                NO_PROJECTS
            } else {
                NOT_LOADED
            },
        ));
        return out;
    }
    let first_live = shown
        .iter()
        .find(|(_, tree)| !side_rows(tree, Some(client.keep()), 5).is_empty())
        .map(|(_, tree)| tree.project.id.clone());
    for (n, (summary, tree)) in shown.iter().enumerate() {
        project_items(
            &mut out,
            tree,
            n,
            summary.views.len(),
            first_live.as_ref() == Some(&tree.project.id),
            active,
            client,
            prefs,
            route,
        );
    }
    out
}

/// The destination counts (`.count` of Inbox and Archive): None when there is none.
pub fn destination_count(id: &str, client: &ClientIndex) -> Option<usize> {
    let count = match id {
        "inbox" => client.inbox().len(),
        "archive" => client.archived(),
        _ => 0,
    };
    (count > 0).then_some(count)
}

/// Whether the sprint `key` is completed (its finished tasks stay listed under it).
pub fn sprint_complete(client: &ClientIndex, key: &SprintKey) -> bool {
    client
        .projects()
        .iter()
        .find(|summary| summary.project.id == key.project.project_id)
        .and_then(|summary| {
            summary
                .sprints
                .iter()
                .find(|s| s.id == key.sprint_id)
                .cloned()
        })
        .is_some_and(|sprint| sprint.queue_state == QueueState::Complete)
}

#[cfg(test)]
mod tests;
