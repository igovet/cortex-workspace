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
    vec!["h:m1", "h:m2", "steps:h:m3", "h:m6", "w:w1", "w:w2"]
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

    // The page fills the main column: the feed column is centred and at most 760 px
    // (`.tl-in`: 808 px with 24 px padding), the composer sits at the bottom.
    let main_x = w.get_laid_out_sidebar();
    let main_width = w.get_laid_out_conversation();
    let owner = one(
        &shell,
        "You: Add an archived flag to tasks and keep old rows readable by both readers.",
        AccessibleRole::Text,
    );
    let reply = one(&shell, "Coordinator: The tasks table has two readers. Before the migration is written I need one decision from you.", AccessibleRole::Text);
    let composer = one(&shell, "Composer", AccessibleRole::Groupbox);
    let at = composer.absolute_position();
    assert!(at.x >= main_x && at.x + composer.size().width <= main_x + main_width);
    assert_eq!(
        at.y + composer.size().height,
        TALL - 12.,
        "the dock keeps 12 px below the composer"
    );
    assert!(composer.size().width <= 760.);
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
    // The composer: its head says the question waits (no separate status line), then
    // the field and the 32 px bar with Attach, Voice, the route and the round send
    // control, all off with why.
    let composer = one(&shell, "Composer", AccessibleRole::Groupbox);
    let c = composer.absolute_position();
    let within = |element: &ElementHandle| {
        let at = element.absolute_position();
        at.y >= c.y && at.y + element.size().height <= c.y + composer.size().height
    };
    let head = one(&shell, "Workers now", AccessibleRole::Groupbox);
    assert!(within(&head));
    let waiting = one(&shell, conversation::WAITING, AccessibleRole::Text);
    assert!(
        within(&waiting),
        "the waiting question is said in the composer's head"
    );
    assert_eq!(
        shown(&shell, conversation::WAITING, AccessibleRole::Text).len(),
        1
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
        assert_eq!(control.size().height, 32.);
    }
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
    // `.dock`: 44rem + 8 px + both 24 px sides at most, 24 px in from the main column.
    let main_width = w.get_laid_out_conversation();
    assert_eq!(composer.size().width, main_width.min(760.) - 48.);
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
    // With no question the composer's head names the lead worker instead.
    assert!(shown(&shell, conversation::WAITING, AccessibleRole::Text).is_empty());
    one(&shell, "Implementer, Waiting for you", AccessibleRole::Text);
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
    let mut expected = feed_keys();
    expected.insert(4, "h:m7");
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
}

#[test]
fn escape_closes_a_sheet_over_the_conversation() {
    let shell = open(960., 540.);
    shell.open_href("/m/local/t/t3");
    advance(300);
    let w = shell.window();
    let width = w.get_laid_out_conversation();
    click(&one(&shell, "Inspector", AccessibleRole::Button));
    advance(400);
    assert_eq!(w.get_inspector_presentation(), P::Sheet);
    assert!(w.get_sheet_presented());
    // The conversation keeps its width under the sheet.
    assert_eq!(w.get_laid_out_conversation(), width);
    key(&shell, Key::Escape);
    advance(400);
    assert!(!w.get_sheet_presented());
    assert_eq!(w.get_page(), ShellPage::Conversation);
    one(&shell, "Composer", AccessibleRole::Groupbox);
}
