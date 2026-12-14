//! The machine Board on Slint's testing backend: opening it, its columns and cards,
//! opening a card, a card crossing to another column over the 280 ms board token (and a
//! redirect mid-way, and a read that also adds and removes cards), reduced motion
//! placing it at once, an unchanged refresh moving nothing, keyboard moves between
//! cards, and the loading and empty states. Pointer and key input are dispatched to the
//! window; time is the backend's mock clock.

use super::*;
use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleRole, ElementHandle,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{LogicalPosition, SharedString};
use workspace_slint_ui::BoardState;

thread_local! {
    static PLATFORM: () = init_no_event_loop();
}

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn shell(width: f32, height: f32) -> Shell {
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
    shell
}

fn open(width: f32, height: f32) -> Shell {
    let shell = shell(width, height);
    for event in seed::demo().events() {
        shell.accept(&event);
    }
    advance(0);
    shell.open_href("/m/local/board");
    advance(300);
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

fn card(shell: &Shell, title: &str) -> ElementHandle {
    one(shell, title, AccessibleRole::Button)
}

fn x_of(shell: &Shell, title: &str) -> f32 {
    card(shell, title).absolute_position().x
}

fn key(shell: &Shell, text: impl Into<SharedString>) {
    let text = text.into();
    let window = shell.window().window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    advance(0);
}

/// Presses on an element and releases away from it: it takes focus without activating.
fn focus(shell: &Shell, element: &ElementHandle) {
    let at = element.absolute_position();
    let size = element.size();
    let inside = LogicalPosition::new(at.x + size.width / 2., at.y + 10.);
    let away = LogicalPosition::new(1., 1.);
    let button = PointerEventButton::Left;
    let window = shell.window().window();
    window.dispatch_event(WindowEvent::PointerPressed {
        position: inside,
        button,
    });
    window.dispatch_event(WindowEvent::PointerMoved { position: away });
    window.dispatch_event(WindowEvent::PointerReleased {
        position: away,
        button,
    });
    advance(0);
}

/// The webview geometry at 1280 px: the 1008 px main column holds four open columns
/// and two 34 px strips; the lanes stop 6 px short of its end, so each open column is
/// (1008 - 6 - 68) / 4 = 233.5 px (the webview draws 233 and 234 px columns).
const COLUMN: f32 = 233.5;
const STRIP: f32 = 34.;

/// The demo board with t1 moved to `status`, as a refreshed board reply.
fn move_t1(shell: &Shell, status: &str) {
    let demo = seed::demo();
    let mut tasks = demo.boards[0].1.clone();
    tasks[0] = seed::task("t1", "alpha", "Fix the login form", status, None);
    shell.accept(&demo.board_update("alpha", &tasks));
}

/// One refreshed alpha reply that moves t1 to `status` and also changes the card set:
/// t4 is gone and t7 (Done) and, with `t6`, t6 (Working) are new. The open columns stay
/// the same, so only t1 changes column. Without `t6` the reply follows one with it, so
/// it is reconciled from that board (t6 leaves).
fn move_t1_and_change_cards(shell: &Shell, status: &str, t6: bool) {
    let alpha = |status: &str, t6: bool| {
        let mut tasks = vec![
            seed::task("t1", "alpha", "Fix the login form", status, None),
            seed::task("t2", "alpha", "Port the board", "working", Some("s1")),
            seed::task(
                "t3",
                "alpha",
                "Answer the schema question",
                "needs_you",
                Some("s1"),
            ),
        ];
        if t6 {
            tasks.push(seed::task(
                "t6",
                "alpha",
                "Plan the next slice",
                "working",
                None,
            ));
        }
        tasks.push(seed::task("t7", "alpha", "Tag the release", "done", None));
        tasks
    };
    let mut demo = seed::demo();
    if !t6 {
        demo.boards[0].1 = alpha(status, true);
    }
    shell.accept(&demo.board_update("alpha", &alpha(status, t6)));
}

#[test]
fn the_board_shows_columns_and_cards_in_the_webview_places() {
    let shell = shell(1280., 800.);
    for event in seed::demo().events() {
        shell.accept(&event);
    }
    advance(0);
    // The sidebar's Board destination opens the machine Board.
    one(&shell, "Board", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    advance(300);
    let w = shell.window();
    assert_eq!(shell.href(), "/m/local/board");
    assert_eq!(w.get_page(), ShellPage::Board);
    assert_eq!(w.get_crumb(), "Board");
    assert_eq!(w.get_board().state, BoardState::Ready);
    // The toolbar (board.tsx `MachineBoard`): the scope button, the Board/List switch
    // and the filter. The scope menu, List and the filter are off, each with why.
    let scope = one(&shell, "Board scope: All projects", AccessibleRole::Button);
    assert_eq!(scope.size().height, 28., "`.scope-btn` is 28 px");
    assert_eq!(scope.accessible_enabled(), Some(false));
    assert_eq!(scope.accessible_description().unwrap(), board::SCOPE_REASON);
    // The toolbar's Board choice lies below the workspace tab of the same name.
    let board_tab = shown(&shell, "Board", AccessibleRole::Tab)
        .into_iter()
        .max_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y))
        .unwrap();
    assert_ne!(
        board_tab.accessible_enabled(),
        Some(false),
        "Board is the view on show"
    );
    assert_eq!(
        board_tab.size().height,
        24.,
        "`.seg > *` is 24 px in its 28 px track"
    );
    let list = one(&shell, "List", AccessibleRole::Tab);
    assert_eq!(list.accessible_enabled(), Some(false));
    assert_eq!(list.accessible_description().unwrap(), board::LIST_REASON);
    assert!(list.absolute_position().x > board_tab.absolute_position().x);
    let filter = one(&shell, "Filter", AccessibleRole::Button);
    assert_eq!((filter.size().width, filter.size().height), (28., 28.));
    assert_eq!(filter.accessible_enabled(), Some(false));
    assert!(
        filter.absolute_position().x > list.absolute_position().x + 400.,
        "the filter sits at the end"
    );

    let main_x = w.get_laid_out_sidebar();
    assert_eq!(main_x, 272.);
    // `.col-h`: the open columns' heads, 38 px tall, `.col` 233.5 px wide here.
    let needs = one(&shell, "Needs you, 1", AccessibleRole::Text);
    let working = one(&shell, "Working, 2", AccessibleRole::Text);
    one(&shell, "Review, 1", AccessibleRole::Text);
    one(&shell, "Done, 1", AccessibleRole::Text);
    assert_eq!(needs.absolute_position().x, main_x);
    assert_eq!(needs.size().height, 38.);
    assert_eq!(needs.size().width, COLUMN - 1.);
    assert_eq!(working.absolute_position().x, main_x + COLUMN + STRIP);
    // Empty columns are strips with their name.
    one(&shell, "Not started, empty", AccessibleRole::Text);
    one(&shell, "Ready to merge, empty", AccessibleRole::Text);

    // `.col-b`: cards 2 px under the head, 8 px in from the column, 8 px apart.
    let first = card(&shell, "Fix the login form");
    let second = card(&shell, "Port the board");
    let head = working.absolute_position();
    assert_eq!(first.absolute_position().x, head.x + 8.);
    assert_eq!(first.absolute_position().y, head.y + 38. + 2.);
    assert_eq!(first.size().width, COLUMN - 1. - 16.);
    // A one-line title: the line, `.card-m` (9 px, the 22 px title, the project on the
    // body's 20 px line and the 16 px state, each 5 px under the last, 7 px) and the
    // 34 px `.card-f`, 119 px; each further title line adds 22 px.
    let cards = w.get_board_cards();
    let lines = |key: &str| {
        cards
            .iter()
            .find(|card| card.key == key)
            .unwrap()
            .title_lines as f32
    };
    assert_eq!(first.size().height, 119. + (lines("t1") - 1.) * 22.);
    assert_eq!(
        second.absolute_position().y,
        first.absolute_position().y + first.size().height + 8.
    );
    assert_eq!(first.accessible_description().unwrap(), "Alpha, Working");
    // Each card has its one action: running work is followed (Open), a question is
    // answered, a result reviewed.
    let open = shown(&shell, "Open", AccessibleRole::Button);
    assert_eq!(open.len(), 2, "both running cards offer Open");
    assert_eq!(
        open[0].size().height,
        24.,
        "`.btn-sm` keeps the pointer size"
    );
    one(&shell, "Answer", AccessibleRole::Button);
    one(&shell, "Review", AccessibleRole::Button);
    assert!(shown(&shell, "Start", AccessibleRole::Button).is_empty());
}

#[test]
fn a_long_title_takes_two_lines_and_moves_the_cards_below_it() {
    let shell = shell(1280., 800.);
    let mut demo = seed::demo();
    let long = "Port the board columns, the cards and the crossing to the native app";
    demo.boards[0].1[0] = seed::task("t1", "alpha", long, "working", None);
    for event in demo.events() {
        shell.accept(&event);
    }
    advance(0);
    shell.open_href("/m/local/board");
    // The card measures its title and the cards are placed again on the next turn.
    advance(300);
    advance(0);
    let w = shell.window();
    let cards = w.get_board_cards();
    let t1 = cards.iter().find(|card| card.key == "t1").unwrap();
    assert_eq!(
        t1.title_lines, 2,
        "`.card-t` clamps a long title to two lines"
    );
    let first = card(&shell, long);
    let second = card(&shell, "Port the board");
    assert_eq!(first.size().height, 119. + 22.);
    assert_eq!(
        second.absolute_position().y,
        first.absolute_position().y + 141. + 8.
    );
    let t2 = cards.iter().find(|card| card.key == "t2").unwrap();
    assert_eq!((t2.lines_before, t2.details_before), (1, 0));
    // The lanes grow with the taller column.
    assert_eq!(w.get_board().tallest_lines, 1);
}

#[test]
fn strips_read_as_one_vertical_word_and_cards_offer_their_menu_off() {
    let shell = open(1280., 800.);
    let w = shell.window();
    let columns = w.get_board_columns();
    let strip = columns
        .iter()
        .find(|column| column.label == "Not started")
        .unwrap();
    assert!(!strip.open);
    // `writing-mode: vertical-rl`: the name is drawn as one turned word (a path taller
    // than it is wide), not as letters stacked one per line.
    assert!(
        !strip.strip_path.is_empty(),
        "no face to draw the vertical word with"
    );
    assert!(strip.strip_path_height > strip.strip_path_width * 3.);
    assert!(strip.strip_path_width < 20.);
    // `.card-a .ib`: each card's task menu, 24 px, off with why.
    let menus = shown(&shell, "Task actions", AccessibleRole::Button);
    assert_eq!(menus.len(), 5);
    for menu in &menus {
        assert_eq!((menu.size().width, menu.size().height), (24., 24.));
        assert_eq!(menu.accessible_enabled(), Some(false));
        assert_eq!(menu.accessible_description().unwrap(), board::MENU_REASON);
    }
}

#[test]
fn opening_a_card_opens_its_task() {
    let shell = open(1280., 800.);
    card(&shell, "Answer the schema question").mock_single_click(PointerEventButton::Left);
    advance(300);
    assert_eq!(shell.href(), "/m/local/t/t3");
    assert_eq!(shell.window().get_page(), ShellPage::Conversation);
    // Leaving the Board drops its cards.
    assert!(shown(&shell, "Fix the login form", AccessibleRole::Button).is_empty());
    // The card's own action opens the same place.
    shell.back();
    advance(300);
    assert_eq!(shell.window().get_page(), ShellPage::Board);
    one(&shell, "Review", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    advance(300);
    assert_eq!(shell.href(), "/m/local/t/t5");
}

#[test]
fn a_card_crosses_to_its_new_column_over_280_ms() {
    let shell = open(1280., 800.);
    let main_x = shell.window().get_laid_out_sidebar();
    let from = x_of(&shell, "Fix the login form");
    assert_eq!(from, main_x + COLUMN + STRIP + 8.);
    let to = main_x + 2. * COLUMN + STRIP + 8.;
    let card_y = card(&shell, "Fix the login form").absolute_position().y;

    move_t1(&shell, "review");
    advance(0);
    // The crossing starts where the card was drawn.
    assert_eq!(
        one(&shell, "t1", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "moving"
    );
    assert!((x_of(&shell, "Fix the login form") - from).abs() < 1.);
    advance(140);
    let mid = x_of(&shell, "Fix the login form");
    assert!(
        mid > from + 20. && mid < to - 20.,
        "half-way at {mid} between {from} and {to}"
    );
    advance(160);
    assert_eq!(x_of(&shell, "Fix the login form"), to);
    assert_eq!(
        card(&shell, "Fix the login form").absolute_position().y,
        card_y,
        "t1 leads Review"
    );
    assert_eq!(
        one(&shell, "t1", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "still"
    );

    // The card t1 leaves slides up with it (list displacement, DESIGN.md): t5 goes up
    // within Review over the same 280 ms and then rests in t1's old place.
    let t5_from = card(&shell, "Review the cache change")
        .absolute_position()
        .y;
    move_t1(&shell, "done");
    advance(0);
    assert_eq!(
        one(&shell, "t5", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "moving"
    );
    advance(300);
    assert_eq!(
        one(&shell, "t5", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "still"
    );
    assert!(
        card(&shell, "Review the cache change")
            .absolute_position()
            .y
            < t5_from
    );

    // An unchanged refresh moves nothing.
    move_t1(&shell, "done");
    advance(0);
    for task in ["t1", "t2", "t3", "t4", "t5"] {
        assert_eq!(
            one(&shell, task, AccessibleRole::ListItem)
                .accessible_value()
                .unwrap(),
            "still",
            "{task}"
        );
    }
}

/// The drawn rectangle of a card: (left, top, right, bottom).
fn drawn(shell: &Shell, title: &str) -> (f32, f32, f32, f32) {
    let card = card(shell, title);
    let (at, size) = (card.absolute_position(), card.size());
    (at.x, at.y, at.x + size.width, at.y + size.height)
}

/// Presses and releases at one window point: the card drawn on top there takes it.
fn click_at(shell: &Shell, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    let window = shell.window().window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    advance(0);
}

/// Mid-crossing, t1 (changing column) and t5 (sliding down within Review to make room)
/// both move and overlap. The card changing column is drawn and hit on top even though
/// t5 comes later in the model; a neighbour sliding within its column is not lifted
/// over it. The point where both are drawn opens t1, the one on top.
fn the_crossing_card_is_on_top_of_the_sliding_neighbour_at(ms: u64) {
    let shell = open(1280., 800.);
    let t5_rest = drawn(&shell, "Review the cache change");
    move_t1(&shell, "review");
    advance(0);
    for task in ["t1", "t5"] {
        assert_eq!(
            one(&shell, task, AccessibleRole::ListItem)
                .accessible_value()
                .unwrap(),
            "moving",
            "{task}"
        );
    }
    advance(ms);
    let t1 = drawn(&shell, "Fix the login form");
    let t5 = drawn(&shell, "Review the cache change");
    assert!(t5.1 > t5_rest.1, "t5 slides down: {t5:?} from {t5_rest:?}");
    assert_eq!(t5.0, t5_rest.0, "t5 stays in its column");
    let overlap = (
        t1.0.max(t5.0),
        t1.1.max(t5.1),
        t1.2.min(t5.2),
        t1.3.min(t5.3),
    );
    assert!(
        overlap.2 - overlap.0 > 20. && overlap.3 - overlap.1 > 10.,
        "t1 {t1:?} and t5 {t5:?} overlap at {ms} ms"
    );
    // Left part of the overlap: the middle of t1, away from its corner menu.
    click_at(&shell, overlap.0 + 6., (overlap.1 + overlap.3) / 2.);
    advance(300);
    assert_eq!(
        shell.href(),
        "/m/local/t/t1",
        "the card drawn on top at {ms} ms"
    );
}

#[test]
fn a_card_changing_column_is_drawn_above_a_neighbour_sliding_down() {
    // The recorded defect sat in the middle of the 280 ms crossing: earlier the two cards
    // barely touch, later t5 has slid below t1.
    for ms in [110, 140, 170] {
        the_crossing_card_is_on_top_of_the_sliding_neighbour_at(ms);
    }
}

#[test]
fn a_card_crosses_while_the_same_read_adds_and_removes_other_cards() {
    let shell = open(1280., 800.);
    let main_x = shell.window().get_laid_out_sidebar();
    let from = x_of(&shell, "Fix the login form");
    let to = main_x + 2. * COLUMN + STRIP + 8.;
    assert_eq!(shell.window().get_board_cards().row_count(), 5);

    // t1 moves to Review in the same reply that drops t4 and adds t6 and t7.
    move_t1_and_change_cards(&shell, "review", true);
    advance(0);
    let w = shell.window();
    let keys: Vec<String> = w
        .get_board_cards()
        .iter()
        .map(|card| card.key.to_string())
        .collect();
    assert_eq!(keys, ["t1", "t2", "t3", "t6", "t7", "t5"]);
    assert!(
        shown(&shell, "Write the release notes", AccessibleRole::Button).is_empty(),
        "t4 is gone"
    );
    // The new cards land at once; t1 keeps its element and crosses from where it was.
    for task in ["t6", "t7"] {
        assert_eq!(
            one(&shell, task, AccessibleRole::ListItem)
                .accessible_value()
                .unwrap(),
            "still",
            "{task}"
        );
    }
    card(&shell, "Plan the next slice");
    card(&shell, "Tag the release");
    assert_eq!(
        one(&shell, "t1", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "moving"
    );
    assert!((x_of(&shell, "Fix the login form") - from).abs() < 1.);
    advance(140);
    let mid = x_of(&shell, "Fix the login form");
    assert!(
        mid > from + 20. && mid < to - 20.,
        "half-way at {mid} between {from} and {to}"
    );

    // A later read that changes the card count again (t6 leaves) does not interrupt it.
    move_t1_and_change_cards(&shell, "review", false);
    advance(0);
    assert_eq!(w.get_board_cards().row_count(), 5);
    assert!(
        shown(&shell, "Plan the next slice", AccessibleRole::Button).is_empty(),
        "t6 is gone"
    );
    assert_eq!(
        one(&shell, "t1", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "moving"
    );
    let still_mid = x_of(&shell, "Fix the login form");
    assert!(
        (still_mid - mid).abs() < 2.,
        "the crossing goes on at {still_mid}, drawn at {mid}"
    );
    advance(160);
    assert_eq!(x_of(&shell, "Fix the login form"), to);
    assert_eq!(
        one(&shell, "t1", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "still"
    );
}

#[test]
fn reduced_motion_places_a_card_at_once_when_the_card_set_changes_too() {
    let shell = open(1280., 800.);
    workspace_slint_ui::set_reduced_motion(shell.window(), true);
    advance(0);
    let main_x = shell.window().get_laid_out_sidebar();
    move_t1_and_change_cards(&shell, "review", true);
    advance(0);
    assert_eq!(
        x_of(&shell, "Fix the login form"),
        main_x + 2. * COLUMN + STRIP + 8.
    );
    assert_eq!(
        one(&shell, "t1", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "still"
    );
    card(&shell, "Plan the next slice");
    assert!(shown(&shell, "Write the release notes", AccessibleRole::Button).is_empty());
}

#[test]
fn a_redirected_crossing_continues_from_where_the_card_is_drawn() {
    let shell = open(1280., 800.);
    let from = x_of(&shell, "Fix the login form");
    move_t1(&shell, "review");
    advance(0);
    advance(140);
    let mid = x_of(&shell, "Fix the login form");
    assert!(mid > from + 20.);
    // Redirected to Done half-way: it goes on from its drawn place, never back.
    move_t1(&shell, "done");
    advance(0);
    let redirected = x_of(&shell, "Fix the login form");
    assert!(
        (redirected - mid).abs() < 2.,
        "redirect starts at {redirected}, drawn at {mid}"
    );
    advance(300);
    let done = one(&shell, "Done, 2", AccessibleRole::Text)
        .absolute_position()
        .x;
    assert_eq!(x_of(&shell, "Fix the login form"), done + 8.);
}

#[test]
fn reduced_motion_places_a_crossing_card_at_once() {
    let shell = open(1280., 800.);
    workspace_slint_ui::set_reduced_motion(shell.window(), true);
    advance(0);
    let main_x = shell.window().get_laid_out_sidebar();
    move_t1(&shell, "review");
    advance(0);
    assert_eq!(
        x_of(&shell, "Fix the login form"),
        main_x + 2. * COLUMN + STRIP + 8.
    );
    assert_eq!(
        one(&shell, "t1", AccessibleRole::ListItem)
            .accessible_value()
            .unwrap(),
        "still"
    );
}

#[test]
fn arrow_keys_move_between_cards_and_return_opens_one() {
    let shell = open(1280., 800.);
    focus(&shell, &card(&shell, "Fix the login form"));
    assert_eq!(
        shell.href(),
        "/m/local/board",
        "a press that leaves the card does not open it"
    );
    key(&shell, Key::DownArrow);
    assert_eq!(shell.window().get_board_focus_key(), "t2");
    key(&shell, Key::RightArrow);
    assert_eq!(shell.window().get_board_focus_key(), "t5");
    key(&shell, Key::LeftArrow);
    key(&shell, Key::LeftArrow);
    assert_eq!(shell.window().get_board_focus_key(), "t3");
    key(&shell, Key::Return);
    advance(300);
    assert_eq!(shell.href(), "/m/local/t/t3");
}

#[test]
fn an_unread_board_loads_and_an_empty_one_leads_home() {
    // Connected and registered, boards not read yet.
    let shell = shell(1280., 800.);
    let events = seed::demo().events();
    for event in events
        .iter()
        .take_while(|event| !matches!(event, Event::Store(_)))
    {
        shell.accept(event);
    }
    shell.open_href("/m/local/board");
    advance(300);
    assert_eq!(shell.window().get_board().state, BoardState::Loading);
    one(&shell, board::LOADING, AccessibleRole::Text);

    // Projects without tasks: one compact block with one action.
    let shell = self::shell(1280., 800.);
    let mut empty = seed::demo();
    for board in &mut empty.boards {
        board.1.clear();
    }
    empty.conversations.clear();
    empty.overlays.clear();
    for event in empty.events() {
        shell.accept(&event);
    }
    shell.open_href("/m/local/board");
    advance(300);
    let w = shell.window();
    assert_eq!(w.get_board().state, BoardState::Empty);
    one(&shell, board::NO_TASKS, AccessibleRole::Text);
    one(&shell, board::BACK_HOME, AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    advance(300);
    assert_eq!(w.get_page(), ShellPage::Home);
}
