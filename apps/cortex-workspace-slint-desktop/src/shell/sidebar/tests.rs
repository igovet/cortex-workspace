use super::*;
use crate::shell::{
    client::Seed,
    nav::split_href,
    seed::{demo, project, task},
};
use workspace_client_core::{
    nav::router::{href_of, parse_route},
    persist::storage::MemoryStorage,
};

fn at(href: &str) -> Route {
    let (path, search) = split_href(href);
    parse_route(path, search)
}

fn seeded(seed: &Seed) -> ClientIndex {
    let mut client = ClientIndex::new("local", None);
    for event in seed.events() {
        client.accept(&event);
    }
    client
}

fn shape(items: &[SideItem]) -> Vec<(SideKind, String)> {
    items
        .iter()
        .map(|item| (item.kind, item.title.clone()))
        .collect()
}

#[test]
fn the_projects_view_lists_the_tree_with_sprint_nesting() {
    let client = seeded(&demo());
    let items = sidebar(&client, &at("/m/local"), &SidebarPrefs::default());
    use SideKind::*;
    assert_eq!(
        shape(&items),
        [
            (ViewHead, "Projects".into()),
            (Project, "Alpha".into()),
            // A sprint with its own tasks under it (asking first), then other live work.
            (Sprint, "Sprint: Native shell".into()),
            (Task, "Answer the schema question".into()),
            (Task, "Port the board".into()),
            (Task, "Fix the login form".into()),
            (All, "All 4".into()),
            (Project, "Beta".into()),
        ]
    );
    let alpha = &items[1];
    assert!(
        alpha.expanded && alpha.expandable,
        "the first project with live rows is open"
    );
    assert_eq!((alpha.tile.as_str(), alpha.tile_index), ("A", 0));
    let beta = &items[7];
    assert!(!beta.expanded && beta.expandable);
    assert_eq!((beta.tile.as_str(), beta.tile_index), ("B", 1));

    let sprint = &items[2];
    assert_eq!(sprint.word, "Done 0 of 2");
    assert_eq!(sprint.icon, "layers");
    let asks = &items[3];
    assert!(asks.nested && asks.warn);
    assert_eq!(asks.word, "Needs you");
    assert_eq!(asks.icon, "question");
    assert_eq!(asks.spoken, "Answer the schema question — Needs you");
    let works = &items[4];
    assert!(works.nested && works.working && !works.warn);
    assert_eq!(works.icon, "working");
    let standalone = &items[5];
    assert!(!standalone.nested && standalone.working);
    // The finished task is not a live row; "All 4" counts every task of the project.
    assert!(items
        .iter()
        .all(|item| item.title != "Write the release notes"));
}

#[test]
fn the_active_work_view_keeps_ongoing_work_and_owner_actions() {
    let client = seeded(&demo());
    let prefs = SidebarPrefs {
        view: SidebarView::Active,
        ..SidebarPrefs::default()
    };
    let items = sidebar(&client, &at("/m/local"), &prefs);
    use SideKind::*;
    assert_eq!(items[0], SideItem::new(ViewHead, "Active work"));
    let titles: Vec<_> = items.iter().map(|item| item.title.as_str()).collect();
    assert!(titles.contains(&"Answer the schema question"));
    assert!(titles.contains(&"Fix the login form"));
    assert!(
        !titles.contains(&"Write the release notes"),
        "done is not active"
    );
    // Active work is flat (`activeTasks`): task rows only, each with its project as a
    // caption, never a project row.
    assert!(items[1..]
        .iter()
        .all(|item| item.kind == Task && !item.caption.is_empty() && !item.nested));
    let asks = items
        .iter()
        .find(|item| item.title == "Answer the schema question")
        .unwrap();
    assert_eq!(asks.caption, "Alpha");
    assert_eq!(asks.icon, "question");
    assert!(!titles.contains(&"Beta"), "no project rows");
    // Nothing active on a machine with only finished work.
    let mut quiet = Seed::new("local");
    quiet.projects = vec![project("gamma", "Gamma")];
    quiet.boards = vec![(
        "gamma".into(),
        vec![task("d", "gamma", "Done", "done", None)],
        vec![],
    )];
    let items = sidebar(&seeded(&quiet), &at("/m/local"), &prefs);
    assert_eq!(
        shape(&items).last().unwrap(),
        &(Empty, NO_ACTIVE.to_string())
    );
}

#[test]
fn a_folded_project_speaks_for_the_unseen_changes_of_its_rows() {
    let seed = demo();
    let mut client = seeded(&seed);
    // t1 starts to ask the owner: a change not opened yet.
    let mut later = demo();
    later.boards[0].1[0] = task("t1", "alpha", "Fix the login form", "needs_you", None);
    let mut rows = workspace_client_core::diff::KeyedRows::default();
    let (_, tasks, _) = &seed.boards[0];
    rows.reconcile(tasks.iter().map(|t| (t.id.clone(), t.clone())))
        .unwrap();
    let event = workspace_client_core::bootstrap::Event::Store(Box::new(
        workspace_client_core::store::StoreChanges {
            board: Some(workspace_client_core::store::BoardChanges {
                project: seed.key("alpha"),
                tasks: rows
                    .reconcile(later.boards[0].1.iter().map(|t| (t.id.clone(), t.clone())))
                    .unwrap(),
                sprints: Default::default(),
                overlays: Default::default(),
                metadata_changed: false,
            }),
            ..Default::default()
        },
    ));
    client.accept(&event);

    let items = sidebar(&client, &at("/m/local"), &SidebarPrefs::default());
    let row = items.iter().find(|item| item.id == "t1").unwrap();
    assert!(row.unseen && row.warn);
    assert_eq!(row.spoken, "Fix the login form — Needs you — new update");
    let alpha = items.iter().find(|item| item.title == "Alpha").unwrap();
    assert!(!alpha.unseen, "the open project lists the row itself");

    let folded = SidebarPrefs {
        expanded: [("alpha".to_string(), false)].into(),
        ..SidebarPrefs::default()
    };
    let items = sidebar(&client, &at("/m/local"), &folded);
    let alpha = items.iter().find(|item| item.title == "Alpha").unwrap();
    assert!(alpha.unseen && !alpha.expanded);
    // `.proj .sig`: the badge of the two tasks that need the owner, in the accent.
    assert_eq!(alpha.spoken, "Alpha, Needs you 2, new updates");
    assert_eq!(
        (alpha.badge.as_str(), alpha.badge_icon, alpha.badge_tone),
        ("2", "question", "question")
    );
    assert!(
        items.iter().all(|item| item.id != "t1"),
        "folded: no task rows"
    );
}

#[test]
fn pinned_tasks_come_first_and_rows_mark_the_page_on_view() {
    let client = seeded(&demo());
    let prefs = SidebarPrefs {
        pins: vec!["t5".into(), "missing".into()],
        ..SidebarPrefs::default()
    };
    let items = sidebar(&client, &at("/m/local/t/t1"), &prefs);
    assert_eq!(items[0], SideItem::new(SideKind::Heading, "Pinned"));
    assert_eq!(
        (items[1].kind, items[1].title.as_str()),
        (SideKind::Pinned, "Review the cache change")
    );
    assert_eq!(items[1].icon, "pin");
    assert_eq!(
        items[2].kind,
        SideKind::ViewHead,
        "a pin of a missing task is not shown"
    );
    let current: Vec<_> = items
        .iter()
        .filter(|item| item.current)
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(current, ["Fix the login form"]);

    let items = sidebar(
        &client,
        &at("/m/local/p/alpha/board"),
        &SidebarPrefs::default(),
    );
    let current: Vec<_> = items
        .iter()
        .filter(|item| item.current)
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(current, ["Alpha"]);
    let items = sidebar(
        &client,
        &at("/m/local/p/alpha/s/s1/board"),
        &SidebarPrefs::default(),
    );
    let current: Vec<_> = items
        .iter()
        .filter(|item| item.current)
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(
        current,
        ["Sprint: Native shell"],
        "a sprint board is the sprint's place"
    );
}

#[test]
fn rows_open_their_addresses() {
    let client = seeded(&demo());
    let items = sidebar(&client, &at("/m/local"), &SidebarPrefs::default());
    let href = |title: &str| {
        let item = items.iter().find(|item| item.title == title).unwrap();
        href_of(&item_route(item, "local", &client).unwrap())
    };
    assert_eq!(href("Alpha"), "/m/local/p/alpha/board");
    assert_eq!(href("All 4"), "/m/local/p/alpha/board");
    assert_eq!(href("Fix the login form"), "/m/local/t/t1");
    assert_eq!(href("Sprint: Native shell"), "/m/local/p/alpha/s/s1/board");
    assert_eq!(
        href_of(&sprint_route("local", "alpha", "s1", false)),
        "/m/local/p/alpha/s/s1/planning",
        "a sprint still planning opens its planning"
    );
    let head = items
        .iter()
        .find(|item| item.kind == SideKind::ViewHead)
        .unwrap();
    assert_eq!(item_route(head, "local", &client), None);
}

#[test]
fn the_list_waits_for_every_board_and_says_when_it_is_empty() {
    let seed = demo();
    let mut client = ClientIndex::new("local", None);
    for event in &seed.events()[..4] {
        client.accept(event);
    }
    let items = sidebar(&client, &at("/m/local"), &SidebarPrefs::default());
    assert_eq!(shape(&items), [(SideKind::Loading, LOADING.to_string())]);

    let items = sidebar(
        &seeded(&Seed::new("local")),
        &at("/m/local"),
        &SidebarPrefs::default(),
    );
    assert_eq!(
        shape(&items),
        [
            (SideKind::ViewHead, "Projects".to_string()),
            (SideKind::Empty, NO_PROJECTS.to_string())
        ]
    );
}

#[test]
fn projects_sort_by_name_when_asked() {
    let mut seed = Seed::new("local");
    seed.projects = vec![project("z", "Zeta"), project("a", "Able")];
    seed.boards = vec![("z".into(), vec![], vec![]), ("a".into(), vec![], vec![])];
    let client = seeded(&seed);
    let names = |prefs: &SidebarPrefs| -> Vec<String> {
        sidebar(&client, &at("/m/local"), prefs)
            .into_iter()
            .filter(|item| item.kind == SideKind::Project)
            .map(|item| item.title)
            .collect()
    };
    let by_name = SidebarPrefs {
        sort: ProjectSort::Name,
        ..SidebarPrefs::default()
    };
    assert_eq!(names(&by_name), ["Able", "Zeta"]);
    assert_eq!(names(&SidebarPrefs::default()).len(), 2);
}

#[test]
fn preferences_are_read_with_the_webview_validation() {
    let mut prefs = Preferences::new(MemoryStorage::default());
    assert_eq!(SidebarPrefs::read(&prefs), SidebarPrefs::default());
    prefs.set(VIEW_KEY, &json!("active")).unwrap();
    prefs.set(SORT_KEY, &json!("activity")).unwrap();
    prefs.set(PINS_KEY, &json!(["t1", "t2"])).unwrap();
    prefs
        .set(EXPANDED_KEY, &json!({"alpha": false, "beta": "yes"}))
        .unwrap();
    let read = SidebarPrefs::read(&prefs);
    assert_eq!(read.view, SidebarView::Active);
    assert_eq!(read.sort, ProjectSort::Activity);
    assert_eq!(read.pins, ["t1", "t2"]);
    assert_eq!(read.expanded, [("alpha".to_string(), false)].into());
    // Values written by something else are checked when read.
    prefs.storage.set(VIEW_KEY, r#""board""#).unwrap();
    prefs.storage.set(PINS_KEY, r#"["t1", 2]"#).unwrap();
    assert!(
        prefs.set(VIEW_KEY, &json!("board")).is_err(),
        "and refused when written"
    );
    let read = SidebarPrefs::read(&prefs);
    assert_eq!(
        read.view,
        SidebarView::Projects,
        "an unknown view is the default"
    );
    assert!(read.pins.is_empty(), "a list with a non-string is invalid");
}

#[test]
fn destination_counts_follow_the_inbox_and_the_archive() {
    let client = seeded(&demo());
    assert_eq!(destination_count("inbox", &client), Some(2));
    assert_eq!(destination_count("archive", &client), None);
    assert_eq!(destination_count("home", &client), None);
}
