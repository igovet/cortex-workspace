use chrono::{TimeZone, Utc};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use workspace_client_core::{
    diff::{KeyedRows, RowOp},
    model::*,
    store::{
        live_graph::{graph_key, GraphStatus, LiveGraphState},
        selectors::{ColumnId, Fact},
        ProjectSummary, TaskView, WorkspaceIndex,
    },
    views::{
        archive, git_actions as git, review, sprint, sprint_blockers as blockers,
        task_actions as actions,
    },
};

fn decode<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}
fn project_key() -> ProjectKey {
    ProjectKey {
        machine_id: "m".into(),
        project_id: "p".into(),
    }
}
fn sprint_key() -> SprintKey {
    SprintKey {
        project: project_key(),
        sprint_id: "sp".into(),
    }
}
fn project() -> Arc<Project> {
    Arc::new(decode(
        json!({"id":"p","machineId":"m","name":"Project","repository":"/p","defaultBranch":"main"}),
    ))
}
fn machine() -> Arc<Machine> {
    Arc::new(decode(
        json!({"id":"m","name":"Computer","kind":"local","connection":{"state":"connected"},"facts":{"retentionDays":30,"ghAvailable":true}}),
    ))
}
fn view(id: &str, status: &str, dependencies: &[&str]) -> TaskView {
    TaskView {
        key: TaskKey {
            project: project_key(),
            task_id: id.into(),
        },
        task: Arc::new(decode(
            json!({"id":id,"projectId":"p","title":id,"description":id,"status":status,"dependencies":dependencies,
            "checkout":{"kind":"main","branch":"main"},"conflict":"none","process":"stopped"}),
        )),
        project: project(),
        machine: Some(machine()),
        sprint: None,
        overlay: None,
        saved: None,
        has_git: Some(true),
        column: ColumnId::Todo,
        unknown: false,
        fact: Fact {
            text: "Process state unknown".into(),
            tone: "st-idle",
            icon: "help",
            spin: false,
        },
        at: None,
        target: "main".into(),
        running: 0,
        resource_wait: None,
        owner_decision: None,
        owner_hold: None,
    }
}
fn sprint_with(ids: &[&str]) -> Sprint {
    decode(
        json!({"id":"sp","projectId":"p","description":"S","planning":"created","runMode":"manual",
        "queueState":"idle","taskIds":ids,"conversation":[]}),
    )
}
fn sprint_index(s: &Sprint, mut views: Vec<TaskView>) -> WorkspaceIndex {
    let sprint = Arc::new(s.clone());
    for v in &mut views {
        v.sprint = Some(sprint.clone());
    }
    let mut index = WorkspaceIndex::default();
    let views: Vec<_> = views.into_iter().map(Arc::new).collect();
    index
        .views
        .reconcile_shared(views.iter().map(|v| (v.key.clone(), v.clone())))
        .unwrap();
    index
        .summaries
        .reconcile([(
            project_key(),
            ProjectSummary {
                project: project(),
                machine: Some(machine()),
                offline: false,
                confirmed: true,
                status: None,
                views,
                counts: BTreeMap::new(),
                sprints: vec![sprint],
                planning_facts: BTreeMap::new(),
                archived: 0,
                worktrees: 0,
                at: None,
            },
        )])
        .unwrap();
    index
}

fn result_overlay(checks: Value) -> TaskOverlay {
    decode(
        json!({"taskId":"check","workspaceDigest":"digest","conflict":"none","process":"stopped",
        "result":{"version":2,"kind":"work","digest":"digest","summary":"Updated","acceptanceAvailable":true,"checks":checks}}),
    )
}

#[test]
fn review_uses_service_acknowledgement_and_excludes_manual_and_informational_checks() {
    let mut v = view("check", "review", &[]);
    let mut r = result_overlay(json!([
        {"name":"Completed","kind":"automated","outcome":"passed","detail":""},
        {"name":"Manual","kind":"manual","outcome":"not_run","detail":""}
    ]));
    assert_eq!(
        review::checks_line(&r.result.as_ref().unwrap().checks, false),
        "1 passed"
    );
    assert_eq!(
        review::checks_line(&r.result.as_ref().unwrap().checks, true),
        "1 passed, 1 not run"
    );
    v.overlay = Some(Arc::new(r.clone()));
    assert!(!review::accept_needs_tick(&v));
    assert!(review::accept_blocked(&v).is_none());
    r.review = Some(decode(json!({"accept":true,"acknowledgeOpenChecks":true})));
    v.overlay = Some(Arc::new(r.clone()));
    assert!(review::accept_needs_tick(&v));
    r.result.as_mut().unwrap().checks.push(decode(json!({
        "name":"Worker","outcome":"not_run","detail":"Tool unavailable","technicalReason":"Tool unavailable"
    })));
    r.review.as_mut().unwrap().acknowledge_open_checks = Some(false);
    v.overlay = Some(Arc::new(r.clone()));
    assert!(!review::accept_needs_tick(&v));
    assert!(review::accept_blocked(&v).is_none());
    r.result.as_mut().unwrap().checks[2].technical_reason = None;
    v.overlay = Some(Arc::new(r));
    assert_eq!(
        review::accept_blocked(&v).as_deref(),
        Some("Run the unpassed checks first. Only a recorded technical blocker permits acceptance")
    );
    assert_eq!(review::sentence(" Recorded reason. "), "Recorded reason.");
}

#[test]
fn settled_answer_and_drift_have_distinct_review_actions() {
    let mut v = view("check", "review", &[]);
    let mut r = result_overlay(json!([]));
    let result = r.result.as_mut().unwrap();
    result.kind = Some(ResultKind::Answer);
    v.overlay = Some(Arc::new(r.clone()));
    assert!(!review::accept_needs_tick(&v));
    assert!(review::accept_blocked(&v).is_none());
    r.presentation.workspace_digest = Some("different".into());
    v.overlay = Some(Arc::new(r));
    let review = review::ReviewModel::from_task(&v);
    assert!(review.stale);
    assert_eq!(
        review.accept_blocked.as_deref(),
        Some("This version no longer matches the worktree. Request a new result")
    );
    Arc::make_mut(&mut v.task).status = Some(TaskStatus::Working);
    assert!(!review::accept_offered(&v));
    Arc::make_mut(&mut v.task).status = Some(TaskStatus::Done);
    assert!(!review::changes_offered(&v));
}

#[test]
fn review_separates_uncertain_merges_and_counts_actual_unresolved_blocks() {
    let mut v = view("check", "ready_to_merge", &[]);
    Arc::make_mut(&mut v.task).execution_id = Some("run".into());
    let f = &mut Arc::make_mut(&mut v.task).presentation;
    f.conflict = Some(ConflictState::Conflict);
    f.merge = Some(decode(
        json!({"conflictId":"cx","gitState":"stopped","finished":false,"files":[
            {"path":"closed","blocks":[{"id":"a","choice":"ours"}]},
            {"path":"open","blocks":[{"id":"b","choice":null},{"id":"c","choice":"theirs"}]}
        ]}),
    ));
    let m = v.presentation().merge.as_ref().unwrap();
    assert_eq!(
        review::conflict_line(m).as_deref(),
        Some("1 block left in 1 file")
    );
    assert_eq!(review::conflict_facts(m).unwrap().first_open, Some("open"));
    let c = review::merge_controls(&v);
    assert!(c.finish && c.abort && c.handoff && !c.inspect);
    Arc::make_mut(&mut v.task)
        .presentation
        .merge
        .as_mut()
        .unwrap()
        .git_state = Some("unknown".into());
    let c = review::merge_controls(&v);
    assert!(c.uncertain && c.inspect && !c.finish && !c.abort && !c.handoff);
}

#[test]
fn code_tree_combines_listed_ignored_and_lazy_folders_and_preserves_rows() {
    let paths = vec!["a.txt".into(), "src/b.ts".into()];
    let overview: FolderOverview = decode(json!({"truncated":true,"entries":[
        {"path":"src/.env","dir":false,"ignored":true},{"path":"node_modules","dir":true,"ignored":true}
    ]}));
    let folder: FolderRead = decode(
        json!({"dir":"node_modules","entries":[{"name":"pkg","dir":true}],
        "more":1200,"exact":false}),
    );
    let tree = review::code_tree(
        &paths,
        Some(&overview),
        [("node_modules", review::FolderView::Read(&folder))],
    );
    assert_eq!(
        tree.lazy,
        BTreeSet::from(["node_modules".into(), "node_modules/pkg".into()])
    );
    let closed = BTreeSet::from(["node_modules".into()]);
    let rows = review::tree_rows(&[], &closed, Some(&tree));
    assert_eq!(
        rows.iter()
            .map(|r| (r.path.as_str(), r.ignored))
            .collect::<Vec<_>>(),
        [
            ("a.txt", false),
            ("node_modules", true),
            ("src", false),
            ("src/.env", true),
            ("src/b.ts", false),
            ("", false)
        ]
    );
    let opened = BTreeSet::from(["node_modules/pkg".into()]);
    let open = review::tree_rows(&[], &opened, Some(&tree));
    assert_eq!(
        open.iter()
            .map(|r| (r.path.as_str(), r.kind))
            .collect::<Vec<_>>()[2],
        ("node_modules/pkg", review::TreeKind::Dir)
    );
    assert_eq!(open[3].name, "At least 1,200 more not shown");
    assert_eq!(
        open.last().unwrap().name,
        "Some ignored files are not listed"
    );
    let mut keyed = KeyedRows::default();
    review::reconcile_tree_rows(&mut keyed, rows.clone()).unwrap();
    let file = keyed.rows()[0].1.clone();
    assert!(review::reconcile_tree_rows(&mut keyed, rows)
        .unwrap()
        .is_empty());
    let changes = review::reconcile_tree_rows(&mut keyed, open).unwrap();
    assert_eq!(changes.operations().len(), 2);
    assert!(Arc::ptr_eq(&file, &keyed.rows()[0].1));
}

fn checkout() -> RepositoryCheckout {
    decode(
        json!({"id":"c","projectId":"p","kind":"main","branch":"main","path":"/p","base":"main",
        "upstream":"origin/main","ahead":1,"behind":2,"behindOf":{"main":0},"files":[],"sources":{}}),
    )
}
fn repo() -> ProjectRepository {
    decode(
        json!({"projectId":"p","openBranch":"main","defaultBranch":"main","remote":"example",
        "branches":[],"checkouts":[],"tree":[],"sources":{}}),
    )
}

#[test]
fn split_diff_pairs_runs_and_code_search_uses_sparse_original_line_numbers() {
    let file: FileDiff = decode(
        json!({"path":"a.txt","status":"modified","add":2,"del":3,"hunks":[{
            "header":"@@","staged":false,"lines":[
                {"kind":"ctx","old":1,"new":1,"text":"Context"},
                {"kind":"del","old":2,"text":"Removed"}, {"kind":"del","old":3,"text":" "},
                {"kind":"add","new":1000000000,"text":"AdDéD"}
            ]
        }]}),
    );
    let hunk = &file.hunks[0];
    let rows = review::split_rows(hunk);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].left.as_ref().unwrap().text, "Removed");
    assert_eq!(rows[1].right.as_ref().unwrap().text, "AdDéD");
    assert!(rows[2].right.is_none());
    assert_eq!(review::without_space(hunk).lines.len(), 3);
    assert!(review::partial_diff(&file));
    assert_eq!(review::first_changed(&file), 1000000000);
    let r = repo();
    let c = checkout();
    let diffs = [file];
    let source = review::source_of(&r, &c, &diffs, "a.txt").unwrap();
    assert_eq!(source.line(2), Some(""));
    assert_eq!(source.line(1000000001), None);
    let (hits, count) = review::search_files(&r, &c, &diffs, &["a.txt".into()], "dé", false);
    assert_eq!(count, 1);
    assert_eq!(hits[0].hits[0].line, 1000000000);
}

#[test]
fn git_primary_stopped_pull_and_local_checkout_keep_precise_reasons() {
    let mut c = checkout();
    let mut r = repo();
    let gate = |_| None;
    let offered = |_| true;
    let menu = |c: &RepositoryCheckout, r: &ProjectRepository| {
        let f = git::GitContext {
            checkout: Some(c),
            repo: Some(r),
            task: None,
            mode: None,
            running: None,
            progress: None,
            gate: &gate,
            offered: &offered,
        };
        let items = git::git_items(&f);
        (git::git_primary(&f, &items), items)
    };
    let (primary, items) = menu(&c, &r);
    assert_eq!(primary.id, Some(git::GitItemId::Pull));
    assert_eq!(primary.label, "Pull…");
    assert_eq!(
        items.iter().map(|i| i.id).collect::<Vec<_>>(),
        [
            git::GitItemId::Commit,
            git::GitItemId::Fetch,
            git::GitItemId::Pull,
            git::GitItemId::Push,
            git::GitItemId::PullPush
        ]
    );
    assert_eq!(
        items[3].why.as_deref(),
        Some(format!("{} {}", git::PULL_FIRST, git::DIVERGED).as_str())
    );

    c.operation = Some(CheckoutOperation {
        kind: "rebase".into(),
        conflicts: vec!["a.txt".into()],
    });
    let (primary, items) = menu(&c, &r);
    assert_eq!(primary.id, Some(git::GitItemId::Resolve));
    assert_eq!(items[0].why.as_deref(), Some(git::STOPPED));
    assert_eq!(items[5].sub.as_deref(), Some("1 file in conflict"));
    assert_eq!(
        items[6].why.as_deref(),
        Some("Resolve 1 conflicting file and mark it resolved first")
    );
    assert_eq!(items[7].label, "Abort rebase…");
    c.operation.as_mut().unwrap().conflicts.clear();
    assert_eq!(menu(&c, &r).0.label, "Continue rebase");
    c.operation = None;
    c.upstream = Some(String::new());
    assert_eq!(menu(&c, &r).0.label, "Up to date");
    assert_eq!(git::sync_counts(Some(&r), Some(&c)).unwrap().behind, 0);
    r.remote.clear();
    assert_eq!(menu(&c, &r).1.len(), 1);
}

#[test]
fn needed_shortcut_requires_a_current_stopped_decision() {
    let scope = actions::ActionScope {
        session: None,
        index: &WorkspaceIndex::default(),
        graph: None,
        repo: None,
        inspectable: false,
        pinned: false,
        opener_blocked: None,
        opener_label: "Open editor",
        confirm_stop_label: "Confirm stop",
        delete_worktree_title: "Close and delete worktree folder",
        worktree_unavailable: "Worktree unavailable",
        no_task_worktrees: "No task worktrees",
        task_worktrees: false,
        gate: &|_| None,
        offered: &|_| false,
    };
    let needed = |v: &TaskView| {
        actions::task_actions_for(v, &scope)
            .iter()
            .any(|a| a.id == actions::TaskActionId::Needed)
    };
    let mut v = view("task", "needs_you", &[]);
    Arc::make_mut(&mut v.task).projection = Some(decode(json!({
        "taskId":"task","description":"task","titleAvailability":"unavailable","version":"1",
        "executionId":"execution","phase":"waiting","runtimeState":"WAITING_USER","executionState":"waiting_user",
        "automaticContinuation":{"reviewDeadEnd":{"item":"README.md","count":2}},"warnings":[]
    })));
    assert!(needed(&v));
    Arc::make_mut(&mut v.task).status = Some(TaskStatus::Working);
    assert!(!needed(&v));
    Arc::make_mut(&mut v.task).status = Some(TaskStatus::NeedsYou);
    v.running = 1;
    assert!(!needed(&v));
    v.running = 0;
    Arc::make_mut(&mut v.task)
        .projection
        .as_mut()
        .unwrap()
        .automatic_continuation = None;
    assert!(!needed(&v));
}

#[test]
fn task_actions_update_in_place_and_read_only_gates_return_no_intent() {
    let mut v = view("task", "working", &[]);
    Arc::make_mut(&mut v.task).presentation.process = Some(ProcessState::Live);
    let gate = |op| {
        (op == git::Operation::ArchiveTask).then(|| "Archive is not offered on this device".into())
    };
    let offered = |_| false;
    let scope = actions::ActionScope {
        session: None,
        index: &WorkspaceIndex::default(),
        graph: None,
        repo: None,
        inspectable: false,
        pinned: false,
        opener_blocked: Some("No editor"),
        opener_label: "Open editor",
        confirm_stop_label: "Confirm stop",
        delete_worktree_title: "Close and delete worktree folder",
        worktree_unavailable: "Worktree unavailable",
        no_task_worktrees: "No task worktrees",
        task_worktrees: false,
        gate: &gate,
        offered: &offered,
    };
    let mut menu = KeyedRows::default();
    actions::reconcile_actions(&mut menu, &v, &scope);
    let lookup = |id| (v.key.clone(), id);
    let open = menu
        .get(&lookup(actions::TaskActionId::Open))
        .unwrap()
        .clone();
    assert!(menu
        .get(&lookup(actions::TaskActionId::Stop))
        .unwrap()
        .intent()
        .is_some());
    assert!(menu
        .get(&lookup(actions::TaskActionId::Resume))
        .unwrap()
        .intent()
        .is_none());
    assert!(menu
        .get(&lookup(actions::TaskActionId::Archive))
        .unwrap()
        .intent()
        .is_none());
    assert!(menu
        .get(&lookup(actions::TaskActionId::Preview))
        .unwrap()
        .intent()
        .is_none());

    let task = Arc::make_mut(&mut v.task);
    task.status = Some(TaskStatus::Paused);
    task.presentation.process = Some(ProcessState::Stopped);
    actions::reconcile_actions(&mut menu, &v, &scope);
    assert_eq!(
        menu.get(&lookup(actions::TaskActionId::Stop))
            .unwrap()
            .why
            .as_deref(),
        Some("This task is not running")
    );
    assert!(menu
        .get(&lookup(actions::TaskActionId::Resume))
        .unwrap()
        .intent()
        .is_some());
    assert!(Arc::ptr_eq(
        &open,
        menu.get(&lookup(actions::TaskActionId::Open)).unwrap()
    ));
    assert!(actions::reconcile_actions(&mut menu, &v, &scope).is_empty());
}

#[test]
fn archive_uses_confirmed_retention_anchor_and_does_not_infer_a_deadline() {
    let mut v = view("archive", "done", &[]);
    let at = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 8, 2, 59, 0).unwrap();
    let f = &mut Arc::make_mut(&mut v.task).presentation;
    f.integration = Some(decode(json!({"method":"commit","targetBranch":"main"})));
    f.done_at = Some(at.timestamp_millis());
    f.archive = Some(decode(
        json!({"at": now.timestamp_millis(), "retentionAt":at.timestamp_millis(),"sizeMb":1280}),
    ));
    let index = WorkspaceIndex::default();
    let row = archive::archive_row(&index, Arc::new(v.clone()), &now);
    assert_eq!(row.left, archive::DaysLeft::Days(23));
    assert_eq!(row.outcome, archive::ArchiveOutcome::Committed);
    assert_eq!(row.sub, "Committed to main 1 Jan");
    assert_eq!(archive::size_text(1280.0), "1.3 GB");
    assert_eq!(
        archive::next_cleanup(&machine(), now),
        "Next cleanup today at 03:00 on Computer"
    );
    assert_eq!(
        archive::next_cleanup(&machine(), now + chrono::Duration::minutes(1)),
        "Next cleanup tonight at 03:00 on Computer"
    );

    let m = Arc::make_mut(v.machine.as_mut().unwrap());
    m.facts.as_mut().unwrap().retention_days = None;
    assert_eq!(
        archive::archive_row(&index, Arc::new(v.clone()), &now).left,
        archive::DaysLeft::Unknown
    );
    let a = Arc::make_mut(&mut v.task)
        .presentation
        .archive
        .as_mut()
        .unwrap();
    a.retention_at = Some(RetentionAnchor::NoAutomaticCleanup);
    assert_eq!(
        archive::archive_row(&index, Arc::new(v.clone()), &now).left,
        archive::DaysLeft::Never
    );
    let f = &mut Arc::make_mut(&mut v.task).presentation;
    f.archive.as_mut().unwrap().stop_unconfirmed = Some(true);
    Arc::make_mut(v.machine.as_mut().unwrap()).connection.state = ConnectionState::Disconnected;
    let row = archive::archive_row(&index, Arc::new(v), &now);
    assert_eq!(row.sub, git::ARCHIVE_STOP_UNCONFIRMED);
    assert_eq!(row.blocker.as_deref(), Some("Machine offline"));
    assert_eq!(row.status, Some(("Overdue", "alert")));
}

#[test]
fn sprint_plan_only_binds_the_materialized_version_or_task_rows() {
    let mut s = sprint_with(&["ta", "tb"]);
    let plan: SprintPlan = decode(json!({"version":2,"items":[
        {"key":"a","title":"Title a","description":"a","dependsOn":[]},
        {"key":"b","title":"Title b","description":"b","dependsOn":["a"]}
    ]}));
    let mut history = plan.clone();
    history.version = 1;
    s.history = Some(vec![history]);
    s.plan = Some(plan);
    s.materialized_version = Some(2);
    let index = sprint_index(
        &s,
        vec![view("ta", "working", &[]), view("tb", "draft", &["ta"])],
    );
    let items = &s.plan.as_ref().unwrap().items;
    let rows = sprint::plan_rows(
        &index,
        &sprint_key(),
        &s,
        items,
        sprint::PlanSource::Infer,
        None,
    );
    assert_eq!(rows[0].word.as_ref().unwrap().text, "Working");
    assert_eq!(rows[1].word.as_ref().unwrap().text, "Blocked");
    assert_eq!(rows[1].waits, [1]);
    let old = &s.history.as_ref().unwrap()[0].items;
    assert!(sprint::plan_rows(
        &index,
        &sprint_key(),
        &s,
        old,
        sprint::PlanSource::Infer,
        None
    )
    .iter()
    .all(|r| !r.backed && r.word.is_none()));
    let copy = items.clone();
    assert!(sprint::plan_rows(
        &index,
        &sprint_key(),
        &s,
        &copy,
        sprint::PlanSource::Infer,
        None
    )
    .iter()
    .all(|r| !r.backed));
    let summary = sprint::sprint_summary(&index, &sprint_key(), &s);
    assert_eq!(summary.plan_rows[1].item.key, "tb");
    assert_eq!(summary.counts[&sprint::WordGroup::Working], 1);
    assert_eq!(summary.rows[1].checks, "Waits for ta");
    let index = sprint_index(&s, vec![view("ta", "working", &[])]);
    let partial = sprint::plan_rows(
        &index,
        &sprint_key(),
        &s,
        items,
        sprint::PlanSource::Infer,
        None,
    );
    assert!(partial[1].backed && partial[1].view.is_none() && partial[1].word.is_none());
}

#[test]
fn sprint_plan_and_summary_distinguish_automatic_finish_outcomes() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/store/view-reads.json")).unwrap();
    let finishes = &fixture["automaticFinishes"];
    let mut legacy = finishes["committed"]["integration"].clone();
    legacy.as_object_mut().unwrap().remove("committed");

    let mut s = sprint_with(&["ta"]);
    s.run_mode = SprintRunMode::Automatic;
    let items = [decode(json!({"key":"ta","description":"A","dependsOn":[]}))];
    for (integration, has_git, expected) in [
        (
            finishes["committed"]["integration"].clone(),
            true,
            "Done · Committed to main",
        ),
        (
            finishes["alreadyInTarget"]["integration"].clone(),
            true,
            "Done · Already in main",
        ),
        (legacy, true, "Done"),
        (finishes["committed"]["integration"].clone(), false, "Done"),
    ] {
        let mut v = view("ta", "done", &[]);
        v.has_git = Some(has_git);
        Arc::make_mut(&mut v.task).presentation.integration = Some(decode(integration));
        let index = sprint_index(&s, vec![v]);
        let key = sprint_key();
        let rows = sprint::plan_rows(&index, &key, &s, &items, sprint::PlanSource::Tasks, None);
        let summary = sprint::sprint_summary(&index, &key, &s);
        let word = rows[0].word.as_ref().unwrap();
        assert_eq!(word.text, expected);
        assert_eq!(word.group, sprint::WordGroup::Closed);
        assert_eq!(
            (word.tone, word.icon, word.spin),
            ("st-idle", "check", false)
        );
        assert_eq!(&summary.rows[0].word, word);
        assert_eq!(summary.counts[&sprint::WordGroup::Closed], 1);
    }
}

#[test]
fn inline_plan_graph_preserves_words_and_lights_only_an_explicit_link() {
    let items: Vec<PlanItem> = decode(json!([
        {"key":"a","title":"Title a","description":"a","dependsOn":[]},
        {"key":"b","title":"Title b","description":"b","dependsOn":["a"]},
        {"key":"c","title":"Title c","description":"c","dependsOn":["a"]}
    ]));
    let g = sprint::plan_graph(&items, Some("b"));
    assert_eq!((g.width, g.height), (320, 104));
    assert_eq!(
        g.nodes
            .iter()
            .map(|n| (n.x, n.y, n.label.as_str(), n.on))
            .collect::<Vec<_>>(),
        [
            (12, 35, "1 Title a", false),
            (188, 12, "2 Title b", true),
            (188, 58, "3 Title c", false)
        ]
    );
    assert_eq!(
        g.edges.iter().map(|e| e.on).collect::<Vec<_>>(),
        [true, false]
    );
    assert_eq!(g.label, "Task 1 leads to 2, 3.");
    assert_eq!(
        sprint::plan_caption(&items, Some("a")),
        "Task 1 starts first and unblocks 2, 3. Automatic run order, one at a time: 1, 2, 3."
    );
}

#[test]
fn planning_thread_retains_order_answer_metadata_and_unread_state() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/store/view-reads.json")).unwrap();
    let mut s: Sprint = decode(fixture["board"]["boardProduct"]["sprints"][0].clone());
    let mut session = TaskSession {
        plan: None,
        execution: ExecutionKey {
            task: TaskKey {
                project: project_key(),
                task_id: "fixture-task".into(),
            },
            execution_id: "run".into(),
        },
        rows: Vec::new(),
        workers: Vec::new(),
        decisions: vec![decode(json!({
            "kind":"question","id":"q1","from":"Planner","text":"Which recorded scope?","description":"Use a small scope",
            "options":[{"label":"One","recommended":true}],"answer":{"text":"One","at":1767323045230_i64},"withdrawn":false
        }))],
    };
    let v = sprint::SprintView::planning(&s, Some(&session), true);
    assert!(v.conversation_complete);
    assert_eq!(v.asks[0].id.as_str(), "planning");
    assert_eq!(v.asks[0].options[0].label, "Here");
    assert_eq!(
        v.thread.iter().map(|e| e.kind).collect::<Vec<_>>(),
        [
            sprint::ThreadKind::Message,
            sprint::ThreadKind::Qa,
            sprint::ThreadKind::Note,
            sprint::ThreadKind::Event
        ]
    );
    let q = &v.thread[1];
    assert_eq!(q.key, "qa:q1");
    assert_eq!(q.question.as_deref(), Some("Which recorded scope?"));
    assert_eq!(q.at, Some(1767323045230));
    assert!(
        matches!(&q.attachments.as_ref().unwrap()[0],AttachmentInput::Reference(f) if f.name == "sample.txt")
    );
    let mut rows = KeyedRows::default();
    v.reconcile_thread(&mut rows);
    let message = rows.rows()[0].1.clone();
    assert!(v.reconcile_thread(&mut rows).is_empty());
    s.conversation.as_mut().unwrap()[3].text = "Changed one note".into();
    assert!(matches!(
        sprint::SprintView::planning(&s, Some(&session), true)
            .reconcile_thread(&mut rows)
            .operations(),
        [RowOp::Update { .. }]
    ));
    assert!(Arc::ptr_eq(&message, &rows.rows()[0].1));
    let Decision::Question(q) = &mut session.decisions[0] else {
        panic!("expected question");
    };
    q.held = Some(true);
    let held = sprint::SprintView::planning(&s, Some(&session), true);
    assert_eq!(held.asks[0].id.as_str(), "q1");
    assert!(held.thread.iter().all(|e| e.kind != sprint::ThreadKind::Qa));
    s.conversation = None;
    assert!(!sprint::SprintView::planning(&s, None, true).conversation_complete);
}

#[test]
fn blockers_count_drafts_once_and_never_treat_stale_or_cyclic_links_as_clear() {
    let mut s = sprint_with(&["done", "paused", "next", "later", "free", "both"]);
    s.run_mode = SprintRunMode::Automatic;
    s.queue_state = QueueState::Paused;
    let tasks = || {
        vec![
            view("done", "done", &[]),
            view("paused", "paused", &["done"]),
            view("next", "draft", &["paused"]),
            view("later", "draft", &["paused", "next"]),
            view("free", "draft", &["done"]),
            view("both", "draft", &["free", "paused"]),
        ]
    };
    let mut index = sprint_index(&s, tasks());
    let key = sprint_key();
    let ready = blockers::sprint_blockers(&index, &key, &s, None);
    let blockers::SprintBlockerAnalysis::Ready {
        blocked,
        clear,
        blockers: rows,
        waiting,
        ..
    } = &ready
    else {
        panic!("sprint should be ready");
    };
    assert_eq!((*blocked, *clear), (3, 1));
    assert_eq!(rows[0].view.key.task_id.as_str(), "paused");
    assert_eq!(rows[0].immediate, [TaskId::from("next")]);
    assert_eq!(rows[0].later, [TaskId::from("later"), TaskId::from("both")]);
    assert_eq!(
        rows[0].chain,
        [
            TaskId::from("paused"),
            TaskId::from("next"),
            TaskId::from("later")
        ]
    );
    assert_eq!(
        waiting[&TaskId::from("both")],
        [TaskId::from("free"), TaskId::from("paused")]
    );
    let mut rows = KeyedRows::default();
    ready.reconcile_rows(&mut rows);
    assert!(ready.reconcile_rows(&mut rows).is_empty());

    index.orders.insert(
        key.clone(),
        SprintOrder {
            mode: s.run_mode,
            queue_state: s.queue_state,
            working: Vec::new(),
            not_started: vec![SprintOrderPending {
                task_id: "free".into(),
                rank: None,
                reason: Some("deliverable_missing".into()),
                next: false,
                conditional: false,
            }],
        },
    );
    let blockers::SprintBlockerAnalysis::Ready {
        blocked,
        clear,
        outputs,
        ..
    } = blockers::sprint_blockers(&index, &key, &s, None)
    else {
        panic!("sprint should be ready");
    };
    assert_eq!((blocked, clear), (4, 0));
    assert_eq!(outputs[&"free".into()], "Waiting for the required output");

    let graph = LiveSprintGraph {
        contract_version: 1,
        sprint_id: s.id.clone(),
        graph_revision: "a".repeat(64),
        complete: true,
        members: tasks()
            .into_iter()
            .map(|v| LiveSprintMember {
                task_id: v.key.task_id.clone(),
                read_status: LiveMemberRead::Confirmed,
                dependencies: if v.key.task_id.as_str() == "both" {
                    Some(Vec::new())
                } else {
                    v.task.dependencies.clone()
                },
                editable: false,
                can_be_predecessor: true,
                approved_plan_key: None,
            })
            .collect(),
        priority: s.task_ids.clone(),
        order: index.orders[&key].clone(),
        revisions: None,
    };
    let cache = LiveGraphState {
        status: GraphStatus::Ready,
        graph: Some(graph),
        message: None,
    };
    let fresh = graph_key(&index, &key, &s);
    assert!(matches!(
        blockers::sprint_blockers(&index, &key, &s, Some((&fresh, &cache))),
        blockers::SprintBlockerAnalysis::Ready {
            blocked: 3,
            clear: 1,
            ..
        }
    ));
    let mut stale = fresh;
    stale.queue_state = QueueState::Running;
    assert_eq!(
        blockers::sprint_blockers(&index, &key, &s, Some((&stale, &cache))),
        blockers::SprintBlockerAnalysis::Incomplete
    );

    let mut missing = tasks();
    missing.remove(0);
    assert_eq!(
        blockers::sprint_blockers(&sprint_index(&s, missing), &key, &s, None),
        blockers::SprintBlockerAnalysis::Incomplete
    );
    let mut cycle = tasks();
    Arc::make_mut(&mut cycle[2].task).dependencies = Some(vec!["later".into()]);
    assert_eq!(
        blockers::sprint_blockers(&sprint_index(&s, cycle), &key, &s, None),
        blockers::SprintBlockerAnalysis::Cycle
    );
    index
        .summaries
        .reconcile([(
            project_key(),
            ProjectSummary {
                offline: true,
                ..(**index.summaries.get(&project_key()).unwrap()).clone()
            },
        )])
        .unwrap();
    assert_eq!(
        blockers::sprint_blockers(&index, &key, &s, None),
        blockers::SprintBlockerAnalysis::Offline
    );
}

#[test]
fn start_waits_for_confirmed_revision_holds_and_dependencies() {
    let sprint = sprint_with(&["parent", "child"]);
    let mut index = sprint_index(
        &sprint,
        vec![
            view("parent", "working", &[]),
            view("child", "draft", &["parent"]),
        ],
    );
    let key = sprint_key();
    let task_key = TaskKey {
        project: key.project.clone(),
        task_id: "child".into(),
    };
    let child = index.task(&task_key).unwrap().clone();
    let graph: LiveSprintGraph = decode(json!({
        "sprintId":"sp","contractVersion":1,"graphRevision":"c".repeat(64),"complete":true,
        "members":[
            {"taskId":"parent","readStatus":"confirmed","dependencies":[],"editable":false,"canBePredecessor":true},
            {"taskId":"child","readStatus":"confirmed","dependencies":["parent"],"editable":true,"canBePredecessor":true}
        ],"priority":["parent","child"],
        "order":{"mode":"manual","queueState":"idle","working":[],"notStarted":[]},
        "revisions":[{"revisionId":"pending","status":"review","applied":false,"reason":"Adjust plan",
            "changes":[],"held":["child"],"updated":[],"added":[]}]
    }));
    let state = LiveGraphState {
        status: GraphStatus::Ready,
        graph: Some(graph),
        message: None,
    };
    let confirmed = graph_key(&index, &key, &sprint);
    let mut outdated = confirmed.clone();
    outdated.queue_state = QueueState::Paused;
    let gate = |_| None;
    let offered = |_| false;
    let reason = |view: &TaskView, index: &WorkspaceIndex, graph| {
        let scope = actions::ActionScope {
            session: None,
            index,
            graph,
            repo: None,
            inspectable: false,
            pinned: false,
            opener_blocked: None,
            opener_label: "Open editor",
            confirm_stop_label: "Confirm stop",
            delete_worktree_title: "Close and delete worktree folder",
            worktree_unavailable: "Worktree unavailable",
            no_task_worktrees: "No task worktrees",
            task_worktrees: false,
            gate: &gate,
            offered: &offered,
        };
        actions::task_actions_for(view, &scope)
            .into_iter()
            .find(|r| r.id == actions::TaskActionId::Start)
            .unwrap()
            .why
    };
    assert_eq!(
        reason(&child, &index, Some((&confirmed, &state))).as_deref(),
        Some("A sprint revision holds this task back. Apply or reject it on the sprint page first")
    );
    assert_eq!(
        reason(&child, &index, Some((&outdated, &state))).as_deref(),
        Some("Start is controlled by its dependencies or the sprint queue")
    );
    let mut parent = view("parent", "done", &[]);
    Arc::make_mut(&mut parent.task).presentation.closed_as = Some(ClosedAs::External);
    index
        .views
        .reconcile([
            (parent.key.clone(), parent),
            (child.key.clone(), (*child).clone()),
        ])
        .unwrap();
    assert_eq!(reason(&child, &index, None), None);
}

#[test]
fn git_busy_actions_do_not_block_archive_and_missing_pr_address_wins_over_the_gate() {
    let mut v = view("task", "done", &[]);
    Arc::make_mut(&mut v.task).presentation.integration = Some(decode(json!({
        "method":"pr","targetBranch":"main"
    })));
    let c = checkout();
    let r = repo();
    let f = git::GitContext {
        checkout: Some(&c),
        repo: Some(&r),
        task: Some(&v),
        mode: None,
        running: Some(git::GitItemId::Pull),
        progress: Some("Fetching changes…"),
        gate: &|op| (op == git::Operation::OpenPullRequest).then(|| "No opener".into()),
        offered: &|_| true,
    };
    let items = git::git_items(&f);
    assert_eq!(items[0].why.as_deref(), Some(git::RUNNING));
    let archive = items
        .iter()
        .find(|i| i.id == git::GitItemId::Archive)
        .unwrap();
    assert_eq!(archive.label, "Archive task");
    assert_eq!(archive.why, None);
    assert_eq!(
        git::view_pr_item(&v, &f).unwrap().why.as_deref(),
        Some(git::PR_UNKNOWN)
    );
    assert_eq!(git::git_primary(&f, &items).label, "Fetching changes…");
}

#[test]
fn unknown_conflict_file_list_is_not_reported_as_resolved() {
    let mut v = view("task", "ready_to_merge", &[]);
    let mut r = result_overlay(json!([]));
    r.presentation.merge = Some(decode(
        json!({"conflictId":"cx","gitState":"unknown","finished":false}),
    ));
    r.presentation.conflict = Some(ConflictState::Conflict);
    r.git = Some(decode(
        json!({"targetBranch":"main","alreadyInTarget":false,"sameBranch":true,"commitAvailable":false}),
    ));
    v.overlay = Some(Arc::new(r));
    assert_eq!(
        review::conflict_line(v.presentation().merge.as_ref().unwrap()),
        None
    );
    let reason = review::finish_blocked(&v).unwrap();
    assert!(reason
        .starts_with("Which files this task changed in the project folder could not be confirmed"));
    assert!(!reason.contains("no files"));
}

#[test]
fn sprint_working_wait_names_recorded_resource_or_file_wait() {
    let sprint = sprint_with(&["worker"]);
    let mut v = view("worker", "working", &[]);
    v.column = ColumnId::Work;
    v.running = 1;
    let task = Arc::make_mut(&mut v.task);
    task.presentation.process = Some(ProcessState::Live);
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/store/view-reads.json")).unwrap();
    let mut projection: TaskProjection =
        decode(fixture["board"]["projection"]["data"]["value"]["items"][0].clone());
    projection.warnings = vec!["waiting_for_files".into()];
    projection.wait_reason = Some("Waiting for another task to release files".into());
    task.projection = Some(projection);
    v.saved = Some(workspace_client_core::store::TaskCardFacts {
        issue: Some("Other saved status".into()),
        ..Default::default()
    });
    let index = WorkspaceIndex::default();
    let key = sprint_key();
    let word = sprint::word_of(&v, false, &index, &key, &sprint);
    assert_eq!(
        word.text,
        "Work continues; waiting for another task to release files"
    );
    assert_eq!(word.group, sprint::WordGroup::Blocked);
    let projection = Arc::make_mut(&mut v.task).projection.as_mut().unwrap();
    projection.warnings = vec!["waiting_for_sprint_turn".into()];
    projection.wait_reason = Some("Waiting for the task “First” in the sprint queue".into());
    let word = sprint::word_of(&v, false, &index, &key, &sprint);
    assert_eq!(
        word.text,
        "Work continues; waiting for the task “First” in the sprint queue"
    );
    v.resource_wait = Some("Waiting for the task “First” in the sprint queue".into());
    for (marker, cached_running, label) in [
        (None, 0, "Waiting"),
        (None, 1, "Working"),
        (Some("checkout_wait_work_continues"), 0, "Working"),
        (Some("checkout_wait_no_active_work"), 1, "Waiting"),
    ] {
        let projection = Arc::make_mut(&mut v.task).projection.as_mut().unwrap();
        projection.warnings = vec!["waiting_for_sprint_turn".into()];
        projection.warnings.extend(marker.map(str::to_owned));
        v.running = cached_running;
        assert_eq!(
            workspace_client_core::store::selectors::side_word(&v),
            label
        );
        let word = sprint::word_of(&v, false, &index, &key, &sprint);
        let expected = if label == "Working" {
            "Work continues; waiting for the task “First” in the sprint queue"
        } else {
            "Waiting for the task “First” in the sprint queue"
        };
        assert_eq!(word.text, expected);
    }
    Arc::make_mut(&mut v.task)
        .projection
        .as_mut()
        .unwrap()
        .warnings = vec!["memory_headroom".into()];
    let word = sprint::word_of(&v, false, &index, &key, &sprint);
    assert_eq!(word.text, "Work continues; waiting for memory");
}
