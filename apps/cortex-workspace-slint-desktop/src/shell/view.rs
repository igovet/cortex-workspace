//! What the shell frame shows for an address and the client state, without Slint:
//! the page, the title band's place, facts and next action, the sidebar destinations,
//! the connection band and the Inspector's machine section. The words follow the
//! webview (frame.tsx, pages.tsx, workspace.tsx, copy.ts).

use workspace_client_core::{
    bootstrap::StartupState,
    model::{ConnectionState, MachineKind},
    nav::{
        router::{href_of, orchestration_section, Route},
        tabs::tab_title,
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageKind {
    Home,
    NotFound,
    /// A task's Conversation (its first tab), `task` by id.
    Conversation {
        task: String,
    },
    /// The machine Board, of every project or of one (`project` by id).
    Board {
        project: Option<String>,
    },
    /// The Orchestration settings' Defaults page of the machine.
    Settings,
    /// A screen that is not ported to the native app yet.
    Placeholder,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageView {
    pub kind: PageKind,
    pub title: String,
    pub message: String,
}

/// The line a screen that is not in the native app yet shows under its title.
pub const NOT_PORTED: &str = "This screen is not in the native app yet.";
/// copy.ts `disconnected`: the band over the main area while the service is unreachable.
pub const DISCONNECTED: &str = "Not connected to the service. Nothing shown here is current.";

fn route_machine(route: &Route) -> Option<&str> {
    match route {
        Route::Home { machine }
        | Route::Board { machine, .. }
        | Route::Inbox { machine }
        | Route::Archive { machine }
        | Route::New { machine, .. }
        | Route::Project { machine, .. }
        | Route::Sprint { machine, .. }
        | Route::Task { machine, .. } => Some(machine),
        Route::Settings { machine, .. } => machine.as_deref(),
        Route::Root | Route::NotFound { .. } => None,
    }
}

/// The page for `route` (Content in workspace.tsx): an unknown address or another
/// machine's address is Not found with the webview's message; Home is Home; a task's
/// first tab is its Conversation; the machine Board (its board view, not the list) is
/// the Board; the machine's Orchestration settings on Defaults (`/settings/machine/<m>/
/// orchestration`, also `.../defaults` and the machine-scoped `policy` link) is the
/// Settings page; every other screen is a placeholder until it is ported.
pub fn page(route: &Route, machine: &str) -> PageView {
    let not_found = |message: &str| PageView {
        kind: PageKind::NotFound,
        title: "Not found".into(),
        message: message.into(),
    };
    if let Route::NotFound { .. } = route {
        return not_found("This page does not exist");
    }
    if route_machine(route).is_some_and(|on| on != machine) {
        return not_found("This machine is not connected to this Workspace");
    }
    match route {
        Route::Root | Route::Home { .. } => PageView {
            kind: PageKind::Home,
            title: "Home".into(),
            message: String::new(),
        },
        Route::Task {
            task, tab: None, ..
        } => PageView {
            kind: PageKind::Conversation { task: task.clone() },
            title: tab_title(route, |_| None, |_| None, |_| None),
            message: String::new(),
        },
        Route::Board {
            project,
            list: false,
            ..
        } => PageView {
            kind: PageKind::Board {
                project: project.clone(),
            },
            title: tab_title(route, |_| None, |_| None, |_| None),
            message: String::new(),
        },
        Route::Settings {
            machine: Some(_), ..
        } if orchestration_section(route, false) == Some("defaults") => PageView {
            kind: PageKind::Settings,
            title: tab_title(route, |_| None, |_| None, |_| None),
            message: String::new(),
        },
        other => PageView {
            kind: PageKind::Placeholder,
            title: tab_title(other, |_| None, |_| None, |_| None),
            message: NOT_PORTED.into(),
        },
    }
}

/// The title band's place (`crumb` in frame.tsx). Project, task and sprint places name
/// their object; until those names are read the tab title's fallback stands in.
pub fn crumb(route: &Route) -> String {
    match route {
        Route::Root | Route::Home { .. } => "Home".into(),
        Route::Settings { .. } => "Settings".into(),
        Route::NotFound { .. } => "Not found".into(),
        other => tab_title(other, |_| None, |_| None, |_| None),
    }
}

fn area(route: &Route) -> bool {
    matches!(route, Route::Project { view: Some(view), .. } if matches!(view.as_str(), "code" | "git" | "worktrees"))
}

/// The title band's next action (`.tb-actions` in frame.tsx): New task, except on a
/// task or sprint (their own actions), the Archive, New, Settings and the Code and Git
/// areas.
pub fn next_action(route: &Route) -> Option<&'static str> {
    match route {
        Route::Task { .. }
        | Route::Sprint { .. }
        | Route::Archive { .. }
        | Route::New { .. }
        | Route::Settings { .. } => None,
        other if area(other) => None,
        _ => Some("New task"),
    }
}

/// A task's next action while its question waits (`TaskActions` "answer"): it reveals
/// the question card.
pub const ANSWER: &str = "Answer";

/// Whether a task offers Answer (`answering` in task-actions-model.ts): a live task
/// without an integration conflict that waits on the owner (its column is Needs you,
/// or a question of it is open). The webview also leaves out a task in recovery and
/// counts the session's open questions, which the shell frame does not read.
pub fn answering(view: &workspace_client_core::store::TaskView) -> bool {
    use workspace_client_core::{
        model::{ConflictState, Decision},
        store::{
            session_model::{composer_mode, ComposerMode},
            ColumnId,
        },
    };
    composer_mode(view) == ComposerMode::Live
        && view
            .presentation()
            .conflict
            .is_none_or(|conflict| conflict == ConflictState::None)
        && (view.column == ColumnId::Needs
            || matches!(view.owner_decision, Some(Decision::Question(_))))
}

/// The address the next action opens (`ws.newItem("task")`).
pub fn next_action_route(machine: &str) -> Route {
    Route::New {
        machine: machine.into(),
        kind: "task".into(),
        project: None,
        sprint: None,
    }
}

/// A sidebar destination of `.sb-top`. `off_reason` names why the native app cannot
/// open it yet (empty when it can); `strong` is the first line (`.sb-top >
/// .nav:first-child`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    pub id: &'static str,
    pub label: &'static str,
    pub icon: &'static str,
    pub current: bool,
    pub strong: bool,
    pub off_reason: &'static str,
}

/// Why Search is off: the webview's Search opens the command palette.
pub const SEARCH_OFF: &str = "Search is not in the native app yet.";

/// The destinations in the webview's order. Search is shown off until the native app
/// has the palette it opens.
pub fn destinations(route: &Route) -> Vec<Destination> {
    [
        ("new", "New task"),
        ("inbox", "Inbox"),
        ("search", "Search"),
        ("home", "Home"),
        ("board", "Board"),
        ("archive", "Archive"),
    ]
    .into_iter()
    .map(|(id, label)| Destination {
        id,
        label,
        icon: "",
        current: match (id, route) {
            ("new", Route::New { .. }) => true,
            ("inbox", Route::Inbox { .. }) => true,
            ("home", Route::Home { .. }) => true,
            ("board", Route::Board { .. }) => true,
            ("archive", Route::Archive { .. }) => true,
            _ => false,
        },
        strong: id == "new",
        off_reason: if id == "search" { SEARCH_OFF } else { "" },
    })
    .collect()
}

/// The Settings sidebar's one destination (SettingsNav in frame.tsx): Back to
/// workspace, which opens the machine's Home.
pub fn settings_destinations() -> Vec<Destination> {
    vec![Destination {
        id: "home",
        label: "Back to workspace",
        icon: "arrow-left",
        current: false,
        strong: true,
        off_reason: "",
    }]
}

/// The address the sidebar foot's Settings opens (`/settings/app/appearance`).
pub fn settings_route() -> Route {
    Route::Settings {
        machine: None,
        section: "appearance".into(),
        page: None,
        server: None,
        tab: None,
    }
}

/// Whether the phone's title band offers Back (PhoneBar in frame.tsx): there is history
/// and the page is not one of the phone's top pages.
pub fn phone_back(route: &Route, can_back: bool) -> bool {
    can_back
        && !matches!(
            route,
            Route::Root
                | Route::Home { .. }
                | Route::Board { .. }
                | Route::Inbox { .. }
                | Route::Archive { .. }
                | Route::Settings { .. }
                | Route::NotFound { .. }
        )
}

/// The address a destination opens on `machine`.
pub fn destination_route(id: &str, machine: &str) -> Option<Route> {
    let machine = machine.to_owned();
    Some(match id {
        "new" => next_action_route(&machine),
        "inbox" => Route::Inbox { machine },
        "home" => Route::Home { machine },
        "board" => Route::Board {
            machine,
            project: None,
            list: false,
        },
        "archive" => Route::Archive { machine },
        _ => return None,
    })
}

/// What the client knows about its machine, as the shell shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineView {
    pub name: String,
    pub kind: MachineKind,
    /// None until the first startup or connection state arrives.
    pub state: Option<StartupState>,
    /// Projects read from the service (`projects.list`).
    pub projects: usize,
    /// Tasks working and decisions waiting on the owner, once the store index is bound.
    pub working: Option<usize>,
    pub needs_you: Option<usize>,
}

impl Default for MachineView {
    fn default() -> Self {
        Self {
            name: "This computer".into(),
            kind: MachineKind::Local,
            state: None,
            projects: 0,
            working: None,
            needs_you: None,
        }
    }
}

impl MachineView {
    pub fn connected(&self) -> bool {
        matches!(&self.state, Some(StartupState::Connection(info)) if info.state == ConnectionState::Connected)
    }
}

/// The band over the main area (ConnectionNotice in workspace.tsx): shown while the
/// service cannot be reached, with Retry. Nothing is shown while connecting.
pub fn band(machine: &MachineView) -> Option<&'static str> {
    match &machine.state {
        None => None,
        Some(StartupState::Connection(info)) => matches!(
            info.state,
            ConnectionState::Disconnected | ConnectionState::Unavailable
        )
        .then_some(DISCONNECTED),
        Some(_) => Some(DISCONNECTED),
    }
}

/// A title band fact; `warn` marks decisions waiting on the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fact {
    pub text: String,
    pub warn: bool,
}

/// The Home facts (Facts in frame.tsx): the project count when there are projects,
/// and the working and needs-you counts once known, marked "last known" offline.
pub fn facts(route: &Route, machine: &MachineView) -> Vec<Fact> {
    if !matches!(route, Route::Home { .. }) {
        return Vec::new();
    }
    let known = if machine.connected() {
        ""
    } else {
        " last known"
    };
    let mut facts = Vec::new();
    if machine.projects > 0 {
        let plural = if machine.projects == 1 { "" } else { "s" };
        facts.push(Fact {
            text: format!("{} project{plural}", machine.projects),
            warn: false,
        });
    }
    if let Some(working) = machine.working {
        facts.push(Fact {
            text: format!("{working} working{known}"),
            warn: false,
        });
    }
    if let Some(needs) = machine.needs_you {
        let verb = if needs == 1 { "needs" } else { "need" };
        facts.push(Fact {
            text: format!("{needs} {verb} you{known}"),
            warn: needs > 0,
        });
    }
    facts
}

/// The Inspector's machine section (MachinePanel in frame.tsx).
pub fn machine_facts(machine: &MachineView) -> Vec<(&'static str, String)> {
    vec![
        ("Name", machine.name.clone()),
        (
            "Kind",
            match machine.kind {
                MachineKind::Local => "Local",
                MachineKind::Remote => "Remote",
            }
            .into(),
        ),
        (
            "Connection",
            if machine.connected() {
                "Connected"
            } else {
                "Offline"
            }
            .into(),
        ),
        ("Projects", machine.projects.to_string()),
    ]
}

/// The address a route has, for the window's readback.
pub fn address(route: &Route) -> String {
    href_of(route)
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace_client_core::{model::ConnectionInfo, nav::router::parse_route};

    fn at(href: &str) -> Route {
        let (path, search) = crate::shell::nav::split_href(href);
        parse_route(path, search)
    }

    fn state(state: ConnectionState) -> Option<StartupState> {
        Some(StartupState::Connection(ConnectionInfo {
            state,
            reason: None,
            path: None,
        }))
    }

    #[test]
    fn pages_follow_the_webview_content_switch() {
        assert_eq!(page(&at("/m/local"), "local").kind, PageKind::Home);
        let missing = page(&at("/nope"), "local");
        assert_eq!(missing.kind, PageKind::NotFound);
        assert_eq!(missing.message, "This page does not exist");
        let other = page(&at("/m/elsewhere/inbox"), "local");
        assert_eq!(other.kind, PageKind::NotFound);
        assert_eq!(
            other.message,
            "This machine is not connected to this Workspace"
        );
        let inbox = page(&at("/m/local/inbox"), "local");
        assert_eq!(
            (inbox.kind, inbox.title.as_str()),
            (PageKind::Placeholder, "Inbox")
        );
        assert_eq!(
            page(&at("/settings/app/appearance"), "local").title,
            "Settings"
        );
    }

    #[test]
    fn the_place_and_the_next_action_match_the_title_band() {
        assert_eq!(crumb(&at("/m/local")), "Home");
        assert_eq!(crumb(&at("/m/local/board")), "Board");
        assert_eq!(crumb(&at("/nope")), "Not found");
        assert_eq!(crumb(&at("/m/local/new?kind=sprint")), "New sprint");
        assert_eq!(next_action(&at("/m/local")), Some("New task"));
        assert_eq!(next_action(&at("/nope")), Some("New task"));
        assert_eq!(next_action(&at("/m/local/p/a/board")), Some("New task"));
        for none in [
            "/m/local/new",
            "/settings/app/appearance",
            "/m/local/archive",
            "/m/local/t/x",
            "/m/local/p/a/s/s/plan",
            "/m/local/p/a/code",
            "/m/local/p/a/git",
        ] {
            assert_eq!(next_action(&at(none)), None, "{none}");
        }
        assert_eq!(address(&next_action_route("local")), "/m/local/new");
    }

    #[test]
    fn destinations_mark_the_current_page_and_open_their_address() {
        let rows = destinations(&at("/m/local/inbox"));
        assert_eq!(
            rows.iter().map(|row| row.label).collect::<Vec<_>>(),
            ["New task", "Inbox", "Search", "Home", "Board", "Archive"]
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.current)
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            ["inbox"]
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.strong)
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            ["new"]
        );
        // Search opens the webview's palette, which the native app does not have: it is
        // shown, off, with its reason.
        assert_eq!(
            rows.iter()
                .filter(|row| !row.off_reason.is_empty())
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            ["search"]
        );
        for row in rows.into_iter().filter(|row| row.off_reason.is_empty()) {
            let route = destination_route(row.id, "local").unwrap();
            assert!(destinations(&route)
                .iter()
                .any(|other| other.id == row.id && other.current));
        }
        assert_eq!(destination_route("search", "local"), None);
    }

    #[test]
    fn the_band_shows_only_while_the_service_is_out_of_reach() {
        let mut machine = MachineView::default();
        assert_eq!(band(&machine), None, "nothing before the first state");
        machine.state = state(ConnectionState::Connecting);
        assert_eq!(band(&machine), None, "connecting is not lost");
        machine.state = state(ConnectionState::Connected);
        assert_eq!(band(&machine), None);
        for lost in [ConnectionState::Disconnected, ConnectionState::Unavailable] {
            machine.state = state(lost);
            assert_eq!(band(&machine), Some(DISCONNECTED));
        }
        machine.state = Some(StartupState::Unavailable);
        assert_eq!(band(&machine), Some(DISCONNECTED));
    }

    #[test]
    fn home_facts_count_projects_and_say_last_known_offline() {
        let home = at("/m/local");
        let mut machine = MachineView {
            state: state(ConnectionState::Connected),
            ..MachineView::default()
        };
        assert!(
            facts(&home, &machine).is_empty(),
            "no project count without projects"
        );
        machine.projects = 1;
        machine.working = Some(2);
        machine.needs_you = Some(1);
        let shown = facts(&home, &machine);
        assert_eq!(
            shown
                .iter()
                .map(|fact| fact.text.as_str())
                .collect::<Vec<_>>(),
            ["1 project", "2 working", "1 needs you"]
        );
        assert!(shown[2].warn);
        machine.projects = 3;
        machine.needs_you = Some(0);
        machine.state = state(ConnectionState::Disconnected);
        let shown = facts(&home, &machine);
        assert_eq!(
            shown
                .iter()
                .map(|fact| fact.text.as_str())
                .collect::<Vec<_>>(),
            [
                "3 projects",
                "2 working last known",
                "0 need you last known"
            ]
        );
        assert!(!shown[2].warn);
        assert!(
            facts(&at("/m/local/inbox"), &machine).is_empty(),
            "facts are Home's"
        );
    }

    #[test]
    fn the_inspector_names_the_machine_and_its_connection() {
        let mut machine = MachineView {
            projects: 2,
            ..MachineView::default()
        };
        assert_eq!(
            machine_facts(&machine),
            [
                ("Name", "This computer".to_string()),
                ("Kind", "Local".to_string()),
                ("Connection", "Offline".to_string()),
                ("Projects", "2".to_string()),
            ]
        );
        machine.state = state(ConnectionState::Connected);
        assert_eq!(machine_facts(&machine)[2].1, "Connected");
    }
}
