//! The task Conversation page on Slint's testing backend: opening a task, the feed,
//! the question card's options and focus, a later page's row reveal, the loading state,
//! and a sheet over the conversation closing with Escape. Pointer and key input are
//! dispatched to the window; time is the backend's mock clock.

use super::*;
use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleRole, ElementHandle,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::SharedString;
use std::time::Duration;
use workspace_client_core::{diff::KeyedRows, store::StoreChanges};
use workspace_slint_ui::{ConvState, KitPanePresentation as P};

thread_local! {
    static PLATFORM: () = init_no_event_loop();
}

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn open(width: f32, height: f32) -> Shell {
    PLATFORM.with(|_| ());
    let shell = Shell::new(
        ShellOptions {
            size: Some((width, height)),
            startup: false,
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    shell.window().show().unwrap();
    advance(0);
    for event in seed::demo().events() {
        shell.accept(&event);
    }
    advance(0);
    shell
}

/// The laid-out (non-empty, inside the window) elements named `label` with `role`.
fn shown(shell: &Shell, label: &str, role: AccessibleRole) -> Vec<ElementHandle> {
    let size = shell.window().window().size();
    ElementHandle::find_by_accessible_label(shell.window(), label)
        .filter(|element| {
            let at = element.absolute_position();
            let extent = element.size();
            element.accessible_role() == Some(role)
                && extent.width > 0.
                && extent.height > 0.
                && at.x >= 0.
                && at.y >= 0.
                && at.x + extent.width <= size.width as f32 + 0.5
                && at.y + extent.height <= size.height as f32 + 0.5
        })
        .collect()
}

fn one(shell: &Shell, label: &str, role: AccessibleRole) -> ElementHandle {
    let found = shown(shell, label, role);
    assert!(!found.is_empty(), "no laid-out {role:?} {label:?}");
    found.into_iter().next().unwrap()
}

fn click(element: &ElementHandle) {
    element.mock_single_click(PointerEventButton::Left);
    advance(0);
}

fn key(shell: &Shell, text: impl Into<SharedString>) {
    let text = text.into();
    let window = shell.window().window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    advance(0);
}

/// A window height that shows the whole seeded conversation without scrolling.
const TALL: f32 = 1600.;

fn feed_keys() -> Vec<&'static str> {
    // The workers show at their recorded dispatches (`a:<attempt>`), not from the roster.
    vec![
        "h:m1",
        "h:m2",
        "steps:h:m3",
        "h:m6",
        "a:w1-attempt",
        "a:w2-attempt",
    ]
}

#[test]
fn opening_a_task_from_the_sidebar_shows_its_conversation() {
    // Tall enough that the whole feed fits: rows scrolled out of the history view are
    // clipped and not reported.
    let shell = open(1280., TALL);
    click(&one(
        &shell,
        "Answer the schema question — Needs you",
        AccessibleRole::Button,
    ));
    advance(300);
    let w = shell.window();
    assert_eq!(shell.href(), "/m/local/t/t3");
    assert_eq!(w.get_page(), ShellPage::Conversation);
    assert_eq!(w.get_page_title(), "Answer the schema question");
    assert_eq!(w.get_conversation().state, ConvState::Ready);
    assert_eq!(shell.conversation_keys(), feed_keys());

    // The page fills the main column: the feed column is centred and at most 656 px
    // (`.tl-in`: 44rem with 24 px sides); the dock (the composer, folded while the
    // question waits) sits at the bottom.
    let main_x = w.get_laid_out_sidebar();
    let main_width = w.get_laid_out_conversation();
    let owner = one(
        &shell,
        "You: Add an archived flag to tasks and keep old rows readable by both readers.",
        AccessibleRole::Text,
    );
    let reply = one(&shell, "Coordinator: The tasks table has two readers. Before the migration is written I need one decision from you.", AccessibleRole::Text);
    let composer = one(&shell, "Task composer", AccessibleRole::Groupbox);
    let at = composer.absolute_position();
    assert!(at.x >= main_x && at.x + composer.size().width <= main_x + main_width);
    assert_eq!(
        at.y + composer.size().height,
        TALL - 12.,
        "the dock keeps 12 px below the composer"
    );
    assert!(composer.size().width <= 656.);
    // The owner's message ends at the column's end edge; the reply starts at its start.
    assert!(owner.absolute_position().x > reply.absolute_position().x);
    let card = one(&shell, "Question", AccessibleRole::Groupbox);
    assert!(
        card.absolute_position().y < at.y,
        "the question card is above the composer"
    );
    assert_eq!(
        card.accessible_description().unwrap(),
        "Should archived tasks keep their rows in the tasks table?"
    );
    // Back returns to Home.
    click(&one(&shell, "Back", AccessibleRole::Button));
    assert_eq!(w.get_page(), ShellPage::Home);
}

#[test]
fn an_option_is_chosen_by_pointer_and_the_question_takes_keyboard_focus() {
    let shell = open(1280., TALL);
    shell.open_href("/m/local/t/t3");
    advance(300);
    let w = shell.window();
    let options = [
        "Keep them in the tasks table",
        "Move them to an archive table",
        "Decide after the release",
    ];
    for label in options {
        let option = one(&shell, label, AccessibleRole::RadioButton);
        assert_eq!(
            option.accessible_checked(),
            Some(false),
            "{label} starts unchosen"
        );
        assert_eq!(option.accessible_checkable(), Some(true));
    }
    assert_eq!(
        one(&shell, options[0], AccessibleRole::RadioButton)
            .accessible_description()
            .unwrap(),
        "Recommended"
    );
    assert!(!w.get_question_focused());
    w.invoke_focus_question();
    advance(0);
    assert!(w.get_question_focused(), "focus moves to the first option");
    // Space chooses the focused option.
    key(&shell, " ");
    assert_eq!(
        one(&shell, options[0], AccessibleRole::RadioButton).accessible_checked(),
        Some(true)
    );
    click(&one(&shell, options[1], AccessibleRole::RadioButton));
    assert_eq!(
        one(&shell, options[1], AccessibleRole::RadioButton).accessible_checked(),
        Some(true)
    );
    assert_eq!(
        one(&shell, options[0], AccessibleRole::RadioButton).accessible_checked(),
        Some(false)
    );
    // Answering is not available here: Send answer stays off and says why.
    let send = one(&shell, "Send answer", AccessibleRole::Button);
    assert_eq!(send.accessible_enabled(), Some(false));
    assert_eq!(
        send.accessible_description().unwrap(),
        conversation::ANSWER_REASON
    );
    // The separate-message composer is folded while the question waits; opened, its
    // Send stays off and says why.
    assert!(shown(&shell, "Send message", AccessibleRole::Button).is_empty());
    click(&one(
        &shell,
        "Send a separate message to the coordinator",
        AccessibleRole::Button,
    ));
    advance(300);
    let send = one(&shell, "Send message", AccessibleRole::Button);
    assert_eq!(send.accessible_enabled(), Some(false));
    assert_eq!(
        send.accessible_description().unwrap(),
        conversation::SEND_REASON
    );
    // The choice belongs to its question: leaving the task and coming back keeps it
    // while the page lives (the card is rebuilt from the same question).
    shell.open_href("/m/local/t/t1");
    advance(300);
    assert!(shown(&shell, options[1], AccessibleRole::RadioButton).is_empty());
    shell.open_href("/m/local/t/t3");
    advance(300);
    assert_eq!(
        one(&shell, options[1], AccessibleRole::RadioButton).accessible_checked(),
        Some(true)
    );
    assert_eq!(
        one(&shell, options[0], AccessibleRole::RadioButton).accessible_checked(),
        Some(false)
    );
}

#[test]
fn continuous_plan_binds_history_and_reports_to_the_current_version() {
    use workspace_client_core::client::{ClientError, ReportContent};

    let shell = open(1280., TALL);
    shell.open_href("/m/local/t/t3");
    let session = seed::demo()
        .conversations
        .into_iter()
        .find(|(execution, _, _)| execution.task.task_id.as_str() == "t3")
        .unwrap()
        .2
        .unwrap();
    let execution = session.execution.clone();
    let install_summary = |version| {
        let mut session = session.clone();
        session.plan = Some(
            serde_json::from_value(json!({"revision":2,"version":version,"done":1,"total":1}))
                .unwrap(),
        );
        shell.accept(&Event::Store(Box::new(StoreChanges {
            session: Some(std::sync::Arc::new(session)),
            ..StoreChanges::default()
        })));
        advance(300);
    };
    install_summary(33);
    let reads = Rc::new(RefCell::new(Vec::new()));
    let recorded = reads.clone();
    shell.on_plan_wanted(move |request, key, cursor| {
        recorded.borrow_mut().push((request, key.clone(), cursor));
        true
    });
    let reports = Rc::new(RefCell::new(Vec::new()));
    let recorded = reports.clone();
    shell.on_report_wanted(move |request, key, id, cursor| {
        assert_eq!(id, "r_0123456789ab");
        assert!(cursor.is_none());
        recorded.borrow_mut().push((request, key.clone()));
        true
    });

    assert!(reads.borrow().is_empty());
    click(&one(&shell, "Plan, 1 of 1 done", AccessibleRole::Button));
    advance(300);
    assert_eq!(reads.borrow().len(), 1);
    let latest_plan = || reads.borrow().last().unwrap().clone();
    assert_eq!(latest_plan().1, execution);
    assert_eq!(latest_plan().2, None);
    let page = |version, next, reason| {
        serde_json::from_value(json!({"revision":2,"version":version,"nodes":[
            {"id":"step","who":"reviewer","title":"Review","completed":true,"reportId":"r_0123456789ab"}
        ],"historyCursor":next,"history":[{"reason":reason,"added":["step"],"removed":["Old work"]}]}))
        .unwrap()
    };
    let apply = |(reader_request, execution, cursor), result| {
        shell.accept(&Event::PlanPage {
            reader_request,
            execution,
            cursor,
            result,
        });
        advance(300);
    };
    apply(latest_plan(), Ok(page(33, Some(12), "Update")));
    assert!(shell.window().invoke_plan_read(true));
    let stale_history = latest_plan();
    click(&one(&shell, "Step 1", AccessibleRole::Button));
    click(&one(&shell, "Open report", AccessibleRole::Button));
    let stale_report = reports.borrow()[0].clone();

    install_summary(34);
    assert!(shown(&shell, "Back to plan", AccessibleRole::Button).is_empty());
    assert_eq!(latest_plan().2, None);
    apply(latest_plan(), Ok(page(34, Some(12), "Amended")));
    assert!(shell.window().invoke_plan_read(true));
    apply(stale_history, Err(ClientError::Disconnected));
    let plan = shell.window().get_conversation().plan;
    assert!(!plan.failed);
    assert_eq!(plan.history.row_count(), 1);
    apply(latest_plan(), Ok(page(33, None, "Stale version")));
    assert!(shell.window().get_conversation().plan.failed);
    assert!(shell.window().invoke_plan_read(true));
    apply(latest_plan(), Ok(page(34, None, "Earlier")));
    let plan = shell.window().get_conversation().plan;
    assert_eq!(plan.history.row_count(), 2);
    assert_eq!(plan.history.row_data(1).unwrap().reason, "Earlier");
    assert!(!plan.more);

    click(&one(&shell, "Step 1", AccessibleRole::Button));
    click(&one(&shell, "Open report", AccessibleRole::Button));
    let apply_report = |(reader_request, execution), body: &str| {
        shell.accept(&Event::ReportPage {
            reader_request,
            execution,
            report_id: "r_0123456789ab".into(),
            cursor: None,
            result: Ok(ReportContent {
                title: "Report".into(),
                content: body.into(),
                next_cursor: None,
            }),
        });
        advance(300);
    };
    apply_report(stale_report, "Stale report");
    assert!(shown(&shell, "Stale report", AccessibleRole::Text).is_empty());
    apply_report(reports.borrow()[1].clone(), "Current report");
    one(&shell, "Current report", AccessibleRole::Text);

    shell.open_href("/m/local/t/t2");
    advance(300);
    assert!(shown(&shell, "Current report", AccessibleRole::Text).is_empty());
}

#[test]
fn the_question_result_composer_and_workers_follow_the_webview_structure() {
    let shell = open(1280., TALL);
    shell.open_href("/m/local/t/t3");
    advance(300);
    let w = shell.window();
    // `.dc-opts`: the choices in one column, 2 px apart, each at least 44 px tall, with
    // no number before them (the only text in a choice is its label, Recommended and
    // its note).
    let options: Vec<_> = [
        "Keep them in the tasks table",
        "Move them to an archive table",
        "Decide after the release",
    ]
    .into_iter()
    .map(|label| one(&shell, label, AccessibleRole::RadioButton))
    .collect();
    for pair in options.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        assert_eq!(
            a.absolute_position().x,
            b.absolute_position().x,
            "one column"
        );
        assert_eq!(a.size().width, b.size().width);
        assert_eq!(
            b.absolute_position().y,
            a.absolute_position().y + a.size().height + 2.
        );
    }
    for option in &options {
        assert!(option.size().height >= 44.);
        let inside = |label: &str| {
            ElementHandle::find_by_accessible_label(w, label).any(|text| {
                let at = text.absolute_position();
                let o = option.absolute_position();
                at.y >= o.y
                    && at.y < o.y + option.size().height
                    && at.x >= o.x
                    && at.x < o.x + option.size().width
            })
        };
        assert!(
            !["1", "2", "3"].into_iter().any(inside),
            "no option number shows"
        );
    }
    // The answer field and its bar: off while answering is not in the native app.
    let field = one(&shell, "Your answer", AccessibleRole::TextInput);
    assert_eq!(field.accessible_enabled(), Some(false));
    assert!(field.size().height >= 72.);
    assert!(field.absolute_position().y > options[2].absolute_position().y);
    // The result invariant: with a question waiting the result is folded as the
    // previous result, read-only, and no result card shows.
    let fold = one(
        &shell,
        "Previous result v1, read-only.",
        AccessibleRole::Button,
    );
    assert!(shown(&shell, "Result v1", AccessibleRole::Groupbox).is_empty());
    assert_eq!(fold.accessible_expanded(), Some(false));
    click(&fold);
    assert_eq!(
        one(
            &shell,
            "Previous result v1, read-only.",
            AccessibleRole::Button
        )
        .accessible_expanded(),
        Some(true)
    );
    // Workers are compact heads, folded: their goal shows only once opened.
    let explorer = one(&shell, "Show activity for Explorer", AccessibleRole::Button);
    assert_eq!(explorer.size().height, 34.);
    assert!(shown(
        &shell,
        "Map every reader of the tasks table",
        AccessibleRole::Text
    )
    .is_empty());
    click(&explorer);
    one(&shell, "Hide activity for Explorer", AccessibleRole::Button);
    one(
        &shell,
        "Map every reader of the tasks table",
        AccessibleRole::Text,
    );
    // While the question waits the composer is folded (`.mc-fold-surface`): the status
    // capsule says the coordinator waits for the answer, and `Send a separate message
    // to the coordinator` opens the composer.
    let fold = one(&shell, "Task composer", AccessibleRole::Groupbox);
    let f = fold.absolute_position();
    let in_fold = |element: &ElementHandle| {
        let at = element.absolute_position();
        at.y >= f.y && at.y + element.size().height <= f.y + fold.size().height
    };
    let waiting_words = format!("Coordinator, {}", conversation::WAITING);
    let capsule = one(&shell, "Workers now", AccessibleRole::Groupbox);
    assert!(in_fold(&capsule));
    assert!(in_fold(&one(&shell, &waiting_words, AccessibleRole::Text)));
    assert_eq!(shown(&shell, &waiting_words, AccessibleRole::Text).len(), 1);
    assert!(shown(&shell, "Composer", AccessibleRole::Groupbox).is_empty());
    let open_fold = one(
        &shell,
        "Send a separate message to the coordinator",
        AccessibleRole::Button,
    );
    assert_eq!(open_fold.size().height, 30.);
    click(&open_fold);
    advance(300);
    // The opened composer: the capsule above it, the field and the bar with Attach,
    // Voice, the route chip and the round send control, all off with why.
    let composer = one(&shell, "Composer", AccessibleRole::Groupbox);
    let c = composer.absolute_position();
    let within = |element: &ElementHandle| {
        let at = element.absolute_position();
        at.y >= c.y && at.y + element.size().height <= c.y + composer.size().height
    };
    let capsule = one(&shell, "Workers now", AccessibleRole::Groupbox);
    assert_eq!(
        capsule.absolute_position().y + capsule.size().height + 8.,
        c.y,
        "the capsule stands 8 px above the composer"
    );
    let bar: Vec<_> = [
        "Attach files",
        "Voice input",
        "Model and effort: Unavailable · Unavailable",
        "Send message",
    ]
    .into_iter()
    .map(|label| {
        let found: Vec<_> = shown(&shell, label, AccessibleRole::Button)
            .into_iter()
            .filter(&within)
            .collect();
        assert_eq!(found.len(), 1, "{label} in the composer");
        found.into_iter().next().unwrap()
    })
    .collect();
    for control in &bar {
        assert_eq!(control.accessible_enabled(), Some(false));
        assert!(!control.accessible_description().unwrap().is_empty());
    }
    for round in [&bar[0], &bar[1], &bar[3]] {
        assert_eq!((round.size().width, round.size().height), (32., 32.));
    }
    assert_eq!(bar[2].size().height, 24., "the route is a 24 px chip");
    assert!(bar
        .windows(2)
        .all(|pair| pair[0].absolute_position().x < pair[1].absolute_position().x));
    assert_eq!(bar[3].size().width, 32.);
    // The painted `.mc-send` circle is the pointer's 32 px, filling its control.
    let circle = ElementHandle::find_by_element_id(shell.window(), "Composer::send-circle")
        .next()
        .expect("the Send circle");
    assert_eq!((circle.size().width, circle.size().height), (32., 32.));
    assert_eq!(circle.absolute_position(), bar[3].absolute_position());
    assert_eq!(c.y + composer.size().height, TALL - 12.);
    // `.dock`: the message column's own width (44rem less both 24 px sides).
    let _ = w;
    assert_eq!(composer.size().width, 656.);
}

#[test]
fn without_a_waiting_question_the_result_is_a_borderless_card_with_its_checks() {
    PLATFORM.with(|_| ());
    let shell = Shell::new(
        ShellOptions {
            size: Some((1280., TALL)),
            startup: false,
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    shell.window().show().unwrap();
    advance(0);
    // The demo with its question answered away: the result is no longer held.
    let mut demo = seed::demo();
    if let Some(session) = demo.conversations[0].2.as_mut() {
        session.decisions.clear();
    }
    for event in demo.events() {
        shell.accept(&event);
    }
    advance(0);
    shell.open_href("/m/local/t/t3");
    advance(300);
    assert!(shown(&shell, "Question", AccessibleRole::Groupbox).is_empty());
    assert!(shown(
        &shell,
        "Previous result v1, read-only.",
        AccessibleRole::Button
    )
    .is_empty());
    let card = one(&shell, "Result v1", AccessibleRole::Groupbox);
    let eyebrow = one(&shell, "Runtime result", AccessibleRole::Text);
    assert!(eyebrow.absolute_position().y >= card.absolute_position().y);
    // The check that did not run is listed under Not passed, never with the passed one.
    let open = one(&shell, "Not passed, 1", AccessibleRole::Text);
    let unrun = one(&shell, "Store tests: Not run", AccessibleRole::Text);
    assert!(unrun.absolute_position().y > open.absolute_position().y);
    let passed = one(&shell, "Passed checks, 1", AccessibleRole::Button);
    assert_eq!(passed.accessible_expanded(), Some(false));
    assert!(shown(
        &shell,
        "Schema readers mapped: Passed",
        AccessibleRole::Text
    )
    .is_empty());
    click(&passed);
    let row = one(
        &shell,
        "Schema readers mapped: Passed",
        AccessibleRole::Text,
    );
    assert!(row.absolute_position().y > unrun.absolute_position().y);
    // With no question the composer is open, says that sending reopens the task, and
    // the capsule names the lead worker instead.
    assert!(shown(
        &shell,
        &format!("Coordinator, {}", conversation::WAITING),
        AccessibleRole::Text
    )
    .is_empty());
    one(&shell, "Implementer, waiting for you", AccessibleRole::Text);
    one(&shell, "Composer", AccessibleRole::Groupbox);
    one(&shell, conversation::REWORK_EFFECT, AccessibleRole::Text);
    // The result's actions show, off with why.
    for label in ["Review changes", "Ask about result…", "Return for rework"] {
        let action = one(&shell, label, AccessibleRole::Button);
        assert_eq!(action.accessible_enabled(), Some(false), "{label}");
    }
}

#[test]
fn rows_present_on_open_stand_still_and_a_later_row_reveals() {
    let shell = open(1280., TALL);
    shell.open_href("/m/local/t/t3");
    advance(0);
    // Opening shows the whole first read at once.
    let first = one(&shell, "h:m1", AccessibleRole::ListItem);
    let height = first.size().height;
    assert!(height > 30.);
    advance(16);
    assert_eq!(
        one(&shell, "h:m1", AccessibleRole::ListItem).size().height,
        height
    );
    assert_eq!(first.accessible_value(), None);

    // A later page adds one row: only it reveals (list insert, 150 ms).
    let demo = seed::demo();
    let rows = demo.conversations[0].1.clone();
    let mut later = rows.clone();
    later.push(seed::row("m7", "user", "Keep them in the tasks table."));
    let mut held = KeyedRows::default();
    held.reconcile(rows.into_iter().map(|row| (row.key.clone(), row)))
        .unwrap();
    let changes = held
        .reconcile(later.into_iter().map(|row| (row.key.clone(), row)))
        .unwrap();
    shell.accept(&Event::Store(Box::new(StoreChanges {
        history: Some((seed::execution("alpha", "t3"), changes)),
        ..StoreChanges::default()
    })));
    advance(0);
    advance(40);
    let revealing = one(&shell, "h:m7", AccessibleRole::ListItem).size().height;
    advance(400);
    let full = one(&shell, "h:m7", AccessibleRole::ListItem).size().height;
    assert!(
        revealing < full,
        "the new row grows into place ({revealing} < {full})"
    );
    assert_eq!(
        one(&shell, "h:m1", AccessibleRole::ListItem).size().height,
        height
    );
    // The new row is recorded after the dispatches, so it ends the feed.
    let mut expected = feed_keys();
    expected.push("h:m7");
    assert_eq!(shell.conversation_keys(), expected);
}

#[test]
fn a_conversation_not_read_yet_shows_the_loading_skeleton() {
    let shell = open(1280., 800.);
    shell.open_href("/m/local/t/t1");
    advance(0);
    let w = shell.window();
    assert_eq!(w.get_page(), ShellPage::Conversation);
    assert_eq!(w.get_conversation().state, ConvState::Loading);
    assert!(shell.conversation_keys().is_empty());
    assert!(
        !shown(
            &shell,
            "Loading the conversation…",
            AccessibleRole::ProgressIndicator
        )
        .is_empty()
            || ElementHandle::find_by_accessible_label(w, "Loading the conversation…")
                .next()
                .is_some()
    );
    // The composer is there while the history loads.
    one(&shell, "Composer", AccessibleRole::Groupbox);

    // Once its history and the task's facts are both read, the page is shown as a fresh
    // opening (its current result, else its latest entry), as the webview reveals once
    // the facts are read; the history alone keeps the place it opened at.
    let serial = w.get_conversation().open_serial;
    let mut held = KeyedRows::default();
    let changes = held
        .reconcile(
            [seed::row("n1", "user", "Start with the login form.")]
                .into_iter()
                .map(|row| (row.key.clone(), row)),
        )
        .unwrap();
    shell.accept(&Event::Store(Box::new(StoreChanges {
        history: Some((seed::execution("alpha", "t1"), changes)),
        ..StoreChanges::default()
    })));
    advance(0);
    assert_eq!(w.get_conversation().state, ConvState::Ready);
    assert_eq!(w.get_conversation().open_serial, serial);
    // The task's facts arrive with its result.
    let held: Vec<_> = seed::demo()
        .overlays
        .into_iter()
        .filter(|(project, _)| project == "alpha")
        .map(|(_, overlay)| (overlay.task_id.clone(), overlay))
        .collect();
    let mut overlays = KeyedRows::default();
    overlays.reconcile(held.clone()).unwrap();
    let mut later = held;
    let mut fact = seed::result_overlay("t1", "review", 1, "Fixed the login form.", &[]);
    fact.execution_id = Some(seed::execution("alpha", "t1").execution_id);
    later.push((fact.task_id.clone(), fact));
    shell.accept(&Event::Store(Box::new(StoreChanges {
        board: Some(workspace_client_core::store::BoardChanges {
            project: seed::execution("alpha", "t1").task.project,
            tasks: KeyedRows::default().reconcile(std::iter::empty()).unwrap(),
            sprints: KeyedRows::default().reconcile(std::iter::empty()).unwrap(),
            overlays: overlays.reconcile(later).unwrap(),
            metadata_changed: false,
        }),
        ..StoreChanges::default()
    })));
    advance(0);
    assert!(w.get_conversation().result.present);
    assert_eq!(w.get_conversation().open_serial, serial + 1);
    // Later reads of the same conversation keep its place.
    shell.refresh();
    advance(0);
    assert_eq!(w.get_conversation().open_serial, serial + 1);
}

#[test]
fn result_scroll_alignment_when_the_overlay_follows_history() {
    opens_at_the_result(false);
}

#[test]
fn result_scroll_alignment_when_the_overlay_precedes_history() {
    opens_at_the_result(true);
}

#[test]
fn a_late_result_overlay_reveals_the_card_once() {
    let shell = open(960., 540.);
    shell.open_href("/m/local/t/t1");
    advance(0);
    let w = shell.window();
    let execution = seed::execution("alpha", "t1");
    let held: Vec<_> = seed::demo()
        .overlays
        .into_iter()
        .filter(|(project, _)| project == "alpha")
        .map(|(_, overlay)| (overlay.task_id.clone(), overlay))
        .collect();
    let mut overlays = KeyedRows::default();
    overlays.reconcile(held.clone()).unwrap();
    let board = |overlays: workspace_client_core::diff::ChangeSet<_, _>| {
        Event::Store(Box::new(StoreChanges {
            board: Some(workspace_client_core::store::BoardChanges {
                project: execution.task.project.clone(),
                tasks: KeyedRows::default().reconcile(std::iter::empty()).unwrap(),
                sprints: KeyedRows::default().reconcile(std::iter::empty()).unwrap(),
                overlays,
                metadata_changed: false,
            }),
            ..StoreChanges::default()
        }))
    };
    // The task's facts without a result yet, then a long history.
    let bare: workspace_client_core::model::TaskOverlay =
        serde_json::from_value(serde_json::json!({
            "taskId": "t1", "executionId": execution.execution_id, "status": "working"
        }))
        .unwrap();
    let mut later = held.clone();
    later.push((bare.task_id.clone(), bare));
    shell.accept(&board(overlays.reconcile(later).unwrap()));
    advance(0);
    let mut rows = KeyedRows::default();
    let changes = rows
        .reconcile((0..200).map(|n| {
            let row = seed::row(&format!("n{n}"), "assistant", &format!("Step {n}."));
            (row.key.clone(), row)
        }))
        .unwrap();
    shell.accept(&Event::Store(Box::new(StoreChanges {
        history: Some((execution.clone(), changes)),
        ..StoreChanges::default()
    })));
    advance(0);
    advance(300);
    assert!(!w.get_conversation().result.present);
    // Then the result: the page still stands where it opened, so it goes to the result.
    let checks: Vec<(String, &str)> = (0..12)
        .map(|n| (format!("Device check {n}"), "not_run"))
        .collect();
    let checks: Vec<(&str, &str)> = checks.iter().map(|(name, o)| (name.as_str(), *o)).collect();
    let mut fact = seed::result_overlay("t1", "review", 1, "Fixed the login form.", &checks);
    fact.execution_id = Some(execution.execution_id.clone());
    let mut later = held;
    later.push((fact.task_id.clone(), fact));
    shell.accept(&board(overlays.reconcile(later).unwrap()));
    advance(0);
    advance(300);
    let card = ElementHandle::find_by_accessible_label(w, "Result v1")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Groupbox))
        .expect("the result card");
    let meta = one(
        &shell,
        w.get_conversation().result.meta.as_str(),
        AccessibleRole::Text,
    );
    let top = meta.absolute_position().y;
    assert_eq!(
        top - card.absolute_position().y,
        32.,
        "timeline result margin"
    );
    assert_eq!(top, 90., "visible result starts 8 px below the tab strip");
    // Away from the end, `Latest` (`.new-pill`, 26 px) waits above the dock; a press
    // goes to the end and it leaves.
    let latest = one(&shell, "Latest", AccessibleRole::Button);
    assert_eq!(latest.size().height, 26.);
    let composer = one(&shell, "Composer", AccessibleRole::Groupbox);
    assert_eq!(
        latest.absolute_position().y + 26. + 8.,
        composer.absolute_position().y,
        "8 px above the dock"
    );
    click(&latest);
    advance(0);
    assert!(shown(&shell, "Latest", AccessibleRole::Button).is_empty());
    assert!(card.absolute_position().y < 0.);
}

#[test]
fn latest_shows_only_while_the_feed_is_away_from_its_end() {
    // The seeded t3 fits a tall window: its page stands at its end, so no `Latest`.
    let shell = open(1280., TALL);
    shell.open_href("/m/local/t/t3");
    advance(300);
    assert!(shown(&shell, "Latest", AccessibleRole::Button).is_empty());
}

/// Opens t1 before anything of it is read, then reads a long history and the task's
/// facts with a tall result, in either order.
fn opens_at_the_result(facts_first: bool) {
    let shell = open(960., 540.);
    shell.open_href("/m/local/t/t1");
    advance(0);
    let w = shell.window();
    let rows: Vec<_> = (0..1200)
        .map(|n| {
            seed::row(
                &format!("n{n}"),
                if n % 2 == 0 { "user" } else { "assistant" },
                &format!("Message {n} about the login form."),
            )
        })
        .collect();
    let mut held = KeyedRows::default();
    let changes = held
        .reconcile(rows.into_iter().map(|row| (row.key.clone(), row)))
        .unwrap();
    let history = Event::Store(Box::new(StoreChanges {
        history: Some((seed::execution("alpha", "t1"), changes)),
        ..StoreChanges::default()
    }));
    // The task's facts arrive with its result: once both are read the page goes to the
    // result's head (session.tsx reveals the current result once the facts are read).
    let held_overlays: Vec<_> = seed::demo()
        .overlays
        .into_iter()
        .filter(|(project, _)| project == "alpha")
        .map(|(_, overlay)| (overlay.task_id.clone(), overlay))
        .collect();
    let mut overlays = KeyedRows::default();
    overlays.reconcile(held_overlays.clone()).unwrap();
    let mut later = held_overlays;
    // A result taller than the page, so its head can be brought under the tab strip.
    let checks: Vec<(String, &str)> = (0..12)
        .map(|n| (format!("Device check {n}"), "not_run"))
        .collect();
    let checks: Vec<(&str, &str)> = checks.iter().map(|(name, o)| (name.as_str(), *o)).collect();
    let mut fact = seed::result_overlay("t1", "review", 1, "Fixed the login form.", &checks);
    fact.execution_id = Some(seed::execution("alpha", "t1").execution_id);
    later.push((fact.task_id.clone(), fact));
    let facts = Event::Store(Box::new(StoreChanges {
        board: Some(workspace_client_core::store::BoardChanges {
            project: seed::execution("alpha", "t1").task.project,
            tasks: KeyedRows::default().reconcile(std::iter::empty()).unwrap(),
            sprints: KeyedRows::default().reconcile(std::iter::empty()).unwrap(),
            overlays: overlays.reconcile(later).unwrap(),
            metadata_changed: false,
        }),
        ..StoreChanges::default()
    }));
    let (first, second) = if facts_first {
        (facts, history)
    } else {
        (history, facts)
    };
    shell.accept(&first);
    advance(0);
    advance(300);
    shell.accept(&second);
    advance(0);
    advance(300);
    assert!(w.get_conversation().result.present);
    // The card is taller than the page, so it is found whether or not it fits.
    let card = ElementHandle::find_by_accessible_label(w, "Result v1")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Groupbox))
        .expect("the result card");
    let meta = one(
        &shell,
        w.get_conversation().result.meta.as_str(),
        AccessibleRole::Text,
    );
    let top = meta.absolute_position().y;
    assert_eq!(
        top - card.absolute_position().y,
        32.,
        "timeline result margin"
    );
    assert_eq!(top, 90., "visible result starts 8 px below the tab strip");
}

#[test]
fn escape_closes_a_sheet_over_the_conversation() {
    let shell = open(960., 540.);
    shell.open_href("/m/local/t/t3");
    advance(300);
    let w = shell.window();
    let width = w.get_laid_out_conversation();
    // A task's band offers the work panel's toggle (TaskWorkToggle), not the Inspector's.
    assert!(shown(&shell, "Inspector", AccessibleRole::Button).is_empty());
    click(&one(&shell, "Work panel", AccessibleRole::Button));
    advance(400);
    assert_eq!(w.get_detail_presentation(), P::Sheet);
    assert!(w.get_sheet_presented());
    // The conversation keeps its width under the sheet.
    assert_eq!(w.get_laid_out_conversation(), width);
    key(&shell, Key::Escape);
    advance(400);
    assert!(!w.get_sheet_presented());
    assert_eq!(w.get_page(), ShellPage::Conversation);
    // The question waits, so the dock shows the folded composer.
    one(&shell, "Task composer", AccessibleRole::Groupbox);
}

/// A task's title band (`TaskActions` and `BandActions` in the webview): Answer while
/// its question waits, a plain primary button without the New task chevron, then the
/// task's Git action, Commit, off with its reason, and the task menu.
#[test]
fn a_waiting_task_band_offers_answer_then_commit() {
    let shell = open(1280., 800.);
    shell.open_href("/m/local/t/t3");
    advance(300);
    let w = shell.window();
    assert_eq!(w.get_next_action_label(), view::ANSWER);
    let answer = one(&shell, "Answer", AccessibleRole::Button);
    assert!(answer.absolute_position().y < 44.);
    assert!(shown(&shell, "New task or sprint", AccessibleRole::Button)
        .into_iter()
        .all(|b| b.absolute_position().y >= 44.));
    let commit = one(&shell, "Commit…", AccessibleRole::Button);
    assert_eq!(commit.accessible_enabled(), Some(false));
    assert!(commit
        .accessible_description()
        .is_some_and(|d| d.contains("not in the native app")));
    let menu = one(&shell, "Task actions", AccessibleRole::Button);
    // `.task-changes-toggle` leads `.tb-actions`: 28 px, off with why (the Changes
    // view is not native yet); no count while the native app does not know it.
    let changes = one(&shell, "Changes", AccessibleRole::Button);
    assert_eq!(changes.size().height, 28.);
    assert_eq!(changes.accessible_enabled(), Some(false));
    assert!(changes
        .accessible_description()
        .is_some_and(|d| d.contains("not in the native app")));
    // `.tb-actions`: 6 px apart, in this order.
    let end = |e: &ElementHandle| e.absolute_position().x + e.size().width;
    assert_eq!(answer.absolute_position().x, end(&changes) + 6.);
    assert_eq!(commit.absolute_position().x, end(&answer) + 6.);
    assert!(menu.absolute_position().x >= end(&commit) + 6.);
    click(&answer);
    assert_eq!(shell.href(), "/m/local/t/t3", "Answer stays on the task");
    // A task without a waiting question keeps no next action.
    shell.open_href("/m/local/t/t1");
    advance(300);
    assert_eq!(w.get_next_action_label(), "");
}
