//! Home and a task's Conversation in the phone frame (390 x 844, touch layout) on
//! Slint's testing backend: Home -> Conversation -> Back -> Home, the stack pages with
//! the sidebar as the first page, the page switch motion and its reduced-motion form,
//! and the enlarged touch sizes (52 px rows, full non-overlapping 44 px press areas).
//! Home on a desktop window keeps the pointer (webview) sizes.
//!
//! A phone stack keeps the pages it covers laid out, so elements are looked up inside
//! the page under test (its group), never across the whole window.

use super::*;
use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleRole, ElementHandle,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{LogicalPosition, Model, SharedString};
use std::time::Duration;
use workspace_client_core::nav::router::href_of;
use workspace_slint_ui::Theme;

thread_local! {
    static PLATFORM: () = init_no_event_loop();
}

const PHONE: (f32, f32) = (390., 844.);
/// The phone frame's one 56 px title band (PhoneBar in frame.tsx): Menu, Back through the
/// history, the title, Details and More; no window controls, tab strip or second row.
const TITLE_BAND: (f32, f32) = (0., 56.);

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn settle() {
    advance(0);
    advance(500);
}

fn home_href() -> String {
    href_of(&Route::Home {
        machine: "local".into(),
    })
}

fn open((width, height): (f32, f32)) -> Shell {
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
    settle();
    shell
}

/// Laid out: a size, inside the window.
fn laid_out(shell: &Shell, element: &ElementHandle) -> bool {
    let size = shell.window().window().size();
    let at = element.absolute_position();
    let extent = element.size();
    extent.width > 0.
        && extent.height > 0.
        && at.x >= -0.5
        && at.y >= -0.5
        && at.x + extent.width <= size.width as f32 + 0.5
        && at.y + extent.height <= size.height as f32 + 0.5
}

/// The laid-out elements with `role` (and `label`, when given) inside `scope`.
fn within(
    shell: &Shell,
    scope: &ElementHandle,
    label: Option<&str>,
    role: AccessibleRole,
) -> Vec<ElementHandle> {
    let mut query = scope.query_descendants().match_accessible_role(role);
    if let Some(label) = label {
        query = query.match_accessible_label(label);
    }
    query
        .find_all()
        .into_iter()
        .filter(|element| laid_out(shell, element))
        .collect()
}

fn one(shell: &Shell, scope: &ElementHandle, label: &str, role: AccessibleRole) -> ElementHandle {
    let found = within(shell, scope, Some(label), role);
    assert!(!found.is_empty(), "no laid-out {role:?} {label:?}");
    found.into_iter().next().unwrap()
}

/// The one laid-out `role` named `label` anywhere, whose top lies in `band`.
fn in_band(
    shell: &Shell,
    label: &str,
    role: AccessibleRole,
    (top, bottom): (f32, f32),
) -> ElementHandle {
    let found: Vec<_> = ElementHandle::find_by_accessible_label(shell.window(), label)
        .filter(|element| element.accessible_role() == Some(role) && laid_out(shell, element))
        .filter(|element| {
            let y = element.absolute_position().y;
            y >= top && y < bottom
        })
        .collect();
    assert!(
        !found.is_empty(),
        "no {role:?} {label:?} between y {top} and {bottom}"
    );
    found.into_iter().next().unwrap()
}

/// The page group named `label` that lies lowest (the page area's own group, not the
/// stack page above it of the same name).
fn page(shell: &Shell, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(shell.window(), label)
        .filter(|element| {
            element.accessible_role() == Some(AccessibleRole::Groupbox) && laid_out(shell, element)
        })
        .max_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y))
        .unwrap_or_else(|| panic!("the {label} page"))
}

/// The spoken name of Home's first Needs you line ("Kind: what it asks").
fn first_need(shell: &Shell) -> String {
    let need = shell
        .window()
        .get_home_needs()
        .row_data(0)
        .expect("a Needs you line");
    format!("{}: {}", need.kind, need.ask)
}

fn click(element: &ElementHandle) {
    element.mock_single_click(PointerEventButton::Left);
    advance(0);
}

/// A press at a window point (both pointer events), as a finger lands there.
fn press_at(shell: &Shell, x: f32, y: f32) {
    let window = shell.window().window();
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    advance(0);
}

fn key(shell: &Shell, text: impl Into<SharedString>) {
    let text = text.into();
    let window = shell.window().window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    advance(0);
}

/// The press area a touch layout gives an element: at least 44 x 44 px, centred on it.
fn press_area(element: &ElementHandle) -> (f32, f32, f32, f32) {
    let at = element.absolute_position();
    let size = element.size();
    let (w, h) = (size.width.max(44.), size.height.max(44.));
    let (x, y) = (at.x - (w - size.width) / 2., at.y - (h - size.height) / 2.);
    (x, y, x + w, y + h)
}

/// Every laid-out button and radio button inside `scope`, with its label.
fn controls(shell: &Shell, scope: &ElementHandle) -> Vec<(String, ElementHandle)> {
    [AccessibleRole::Button, AccessibleRole::RadioButton]
        .into_iter()
        .flat_map(|role| within(shell, scope, None, role))
        .map(|element| {
            (
                element.accessible_label().unwrap_or_default().to_string(),
                element,
            )
        })
        .collect()
}

/// No two press areas overlap (a shared edge is not an overlap).
fn assert_no_overlap(controls: &[(String, ElementHandle)]) {
    for (i, (a_label, a)) in controls.iter().enumerate() {
        let a_box = press_area(a);
        for (b_label, b) in &controls[i + 1..] {
            let b_box = press_area(b);
            let overlap_x = a_box.2.min(b_box.2) - a_box.0.max(b_box.0);
            let overlap_y = a_box.3.min(b_box.3) - a_box.1.max(b_box.1);
            assert!(
                overlap_x <= 0.5 || overlap_y <= 0.5,
                "the press areas of {a_label:?} {a_box:?} and {b_label:?} {b_box:?} overlap"
            );
        }
    }
}

#[test]
fn phone_home_opens_a_conversation_and_back_returns_home() {
    let shell = open(PHONE);
    let w = shell.window();
    assert!(w.get_phone() && w.get_touch_layout());
    assert_eq!(
        w.get_top_page(),
        KitPane::Conversation,
        "Home opens on the page above the sidebar"
    );
    assert_eq!(w.get_page(), ShellPage::Home);
    assert_eq!(w.get_page_title(), "Home");

    // Home: the Needs you section with its two lines in the inbox order, then the projects.
    let home = page(&shell, "Home");
    assert!(
        home.absolute_position().y >= TITLE_BAND.1,
        "Home starts under the title band"
    );
    // Home is a top page: no history Back in the band.
    assert!(
        ElementHandle::find_by_accessible_label(w, "Back")
            .filter(|b| b.accessible_role() == Some(AccessibleRole::Button) && laid_out(&shell, b))
            .all(|b| b.absolute_position().y >= TITLE_BAND.1),
        "no Back on Home"
    );
    let ask = first_need(&shell);
    let heading = one(&shell, &home, "Needs you, 2", AccessibleRole::Text);
    let line = one(&shell, &home, &ask, AccessibleRole::Button);
    assert!(line.absolute_position().y > heading.absolute_position().y);
    assert_eq!(
        line.accessible_description()
            .as_deref()
            .map(|d| d.starts_with("Alpha / Answer the schema question")),
        Some(true),
        "where the line comes from"
    );
    let review = one(&shell, &home, "Review: Review", AccessibleRole::Button);
    assert!(
        review.absolute_position().y > line.absolute_position().y,
        "Needs you keeps the inbox order"
    );
    let alpha = one(&shell, &home, "Alpha", AccessibleRole::Button);
    assert_eq!(
        alpha.accessible_description().as_deref(),
        Some("2 working, 1 need you, 0 in review")
    );

    // Home -> the task's Conversation, on the same stack page.
    click(&line);
    settle();
    assert_eq!(shell.href(), "/m/local/t/t3");
    assert_eq!(w.get_page(), ShellPage::Conversation);
    assert_eq!(w.get_top_page(), KitPane::Conversation);
    assert_eq!(w.get_page_title(), "Answer the schema question");
    let conversation = page(&shell, "Conversation");
    assert!(!within(
        &shell,
        &conversation,
        Some("Question"),
        AccessibleRole::Groupbox
    )
    .is_empty());

    // The title band names the task and says what it waits for.
    in_band(
        &shell,
        "Answer the schema question",
        AccessibleRole::Text,
        TITLE_BAND,
    );
    in_band(
        &shell,
        "Waiting for your answer",
        AccessibleRole::Text,
        TITLE_BAND,
    );
    let more = in_band(&shell, "Task actions", AccessibleRole::Button, TITLE_BAND);
    assert_eq!(
        more.accessible_enabled(),
        Some(false),
        "no task menu in the native app yet"
    );

    // The title band's Back goes back through the address history: Home again.
    click(&in_band(&shell, "Back", AccessibleRole::Button, TITLE_BAND));
    settle();
    assert_eq!(w.get_address(), home_href());
    assert_eq!(w.get_page(), ShellPage::Home);
    assert_eq!(w.get_top_page(), KitPane::Conversation);
    let home = page(&shell, "Home");
    assert!(
        !within(&shell, &home, Some(&ask), AccessibleRole::Button).is_empty(),
        "Home shows its lines again"
    );
    // The phone band has no Forward (PhoneBar), and no tab strip or window controls.
    for label in ["Forward", "New tab", "Minimize", "Close window"] {
        assert!(
            ElementHandle::find_by_accessible_label(w, label)
                .filter(|b| b.accessible_role() == Some(AccessibleRole::Button))
                .all(|b| b.size().width == 0. || b.size().height == 0.),
            "no {label} on the phone"
        );
    }
}

#[test]
fn the_sidebar_is_the_first_page_and_its_destinations_open_home() {
    let shell = open(PHONE);
    let w = shell.window();
    let home = page(&shell, "Home");
    click(&one(&shell, &home, "Alpha", AccessibleRole::Button));
    settle();
    assert_eq!(
        w.get_address(),
        href_of(&sidebar::project_route("local", "alpha")),
        "a project line opens its board"
    );

    // Menu goes to the stack's first page: the sidebar, which has no Back.
    click(&in_band(&shell, "Menu", AccessibleRole::Button, TITLE_BAND));
    settle();
    assert_eq!(w.get_top_page(), KitPane::Sidebar);
    let sidebar = page(&shell, "Workspace");
    assert!(
        within(&shell, &sidebar, Some("Back"), AccessibleRole::Button).is_empty(),
        "the sidebar page has no Back"
    );
    // Its Home destination opens Home on the page above it.
    let destination = one(&shell, &sidebar, "Home", AccessibleRole::Button);
    assert_eq!(destination.size().height, 52., "the enlarged touch row");
    click(&destination);
    settle();
    assert_eq!(w.get_address(), home_href());
    assert_eq!(w.get_page(), ShellPage::Home);
    assert_eq!(w.get_top_page(), KitPane::Conversation);

    // A task row on the sidebar opens its Conversation; Escape on the page is Back.
    click(&in_band(&shell, "Menu", AccessibleRole::Button, TITLE_BAND));
    settle();
    let sidebar = page(&shell, "Workspace");
    click(&one(
        &shell,
        &sidebar,
        "Answer the schema question — Needs you",
        AccessibleRole::Button,
    ));
    settle();
    assert_eq!(w.get_page(), ShellPage::Conversation);
    assert_eq!(w.get_top_page(), KitPane::Conversation);
    let conversation = page(&shell, "Conversation");
    let option = one(
        &shell,
        &conversation,
        "Keep them in the tasks table",
        AccessibleRole::RadioButton,
    );
    click(&option);
    key(&shell, Key::Escape);
    settle();
    assert_eq!(
        w.get_top_page(),
        KitPane::Sidebar,
        "Escape is Back on a stack page"
    );
}

#[test]
fn home_lines_and_the_conversation_use_the_enlarged_touch_sizes_without_overlap() {
    let shell = open(PHONE);
    let home = page(&shell, "Home");
    // Rows: a Needs you line reads in three lines and is at least 52 px; the project
    // lines are 52 px.
    let line = one(&shell, &home, &first_need(&shell), AccessibleRole::Button);
    assert!(
        line.size().height >= 52.,
        "a Needs you line is {} px",
        line.size().height
    );
    assert!(
        line.size().width >= 340.,
        "the line fills the page width less 16 px sides"
    );
    for project in ["Alpha", "Beta"] {
        let row = one(&shell, &home, project, AccessibleRole::Button);
        assert_eq!(row.size().height, 52., "{project} is an enlarged touch row");
    }
    // Reserve the entire target inside the heading, not just the label width.
    let inbox = one(&shell, &home, "Inbox", AccessibleRole::Button);
    assert_eq!(inbox.size().height, 44.);
    assert!(
        inbox.size().width >= 44.,
        "Inbox must reserve at least 44 px"
    );
    let found = controls(&shell, &home);
    assert_eq!(
        found.len(),
        5,
        "Inbox, two lines, two projects: {:?}",
        found.iter().map(|c| &c.0).collect::<Vec<_>>()
    );
    assert_no_overlap(&found);
    // A press 21 px either side of the link's centre still reaches it (a full 44 px area).
    let at = inbox.absolute_position();
    let (cx, cy) = (
        at.x + inbox.size().width / 2.,
        at.y + inbox.size().height / 2.,
    );
    let inbox_href = href_of(&Route::Inbox {
        machine: "local".into(),
    });
    press_at(&shell, cx + 21., cy);
    settle();
    assert_eq!(shell.window().get_address(), inbox_href);
    shell.back();
    settle();
    press_at(&shell, cx - 21., cy);
    settle();
    assert_eq!(shell.window().get_address(), inbox_href);
    shell.back();
    settle();

    // The conversation at phone width: 52 px option rows, 44 px press areas, no overlap.
    let home = page(&shell, "Home");
    click(&one(
        &shell,
        &home,
        &first_need(&shell),
        AccessibleRole::Button,
    ));
    settle();
    let conversation = page(&shell, "Conversation");
    let option = one(
        &shell,
        &conversation,
        "Keep them in the tasks table",
        AccessibleRole::RadioButton,
    );
    assert!(
        option.size().height >= 52.,
        "a question option is {} px",
        option.size().height
    );
    let found = controls(&shell, &conversation);
    assert!(
        found.len() >= 3,
        "the options and the composer's controls: {:?}",
        found.iter().map(|c| &c.0).collect::<Vec<_>>()
    );
    assert_no_overlap(&found);
    // The composer fills the phone width less 12 px at each side.
    let composer = one(&shell, &conversation, "Composer", AccessibleRole::Groupbox);
    assert_eq!(composer.size().width, 390. - 24.);
}

/// The phone's one title band (PhoneBar, phone.css): 56 px, 44 px controls with full
/// non-overlapping press areas (deviation 1), Menu first and More last.
#[test]
fn the_phone_title_band_is_one_compact_row_with_full_touch_targets() {
    let shell = open(PHONE);
    let home = page(&shell, "Home");
    click(&one(
        &shell,
        &home,
        &first_need(&shell),
        AccessibleRole::Button,
    ));
    settle();
    let band = page(&shell, "Title bar");
    assert_eq!((band.absolute_position().y, band.size().height), (0., 56.));
    assert_eq!(band.size().width, 390.);
    let found = controls(&shell, &band);
    let labels: Vec<_> = found.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(labels, ["Menu", "Back", "Work panel", "Task actions"]);
    for (label, control) in &found {
        assert_eq!(
            (control.size().width, control.size().height),
            (44., 44.),
            "{label}"
        );
    }
    assert_no_overlap(&found);
    // Work panel opens the work panel page; its Back returns.
    click(&found[2].1);
    settle();
    assert_eq!(shell.window().get_top_page(), KitPane::Detail);
}

#[test]
fn a_page_switch_fades_in_and_reduced_motion_keeps_a_short_fade() {
    let shell = open(PHONE);
    let w = shell.window();
    assert!(
        !w.get_page_switching(),
        "nothing animates while the page stays"
    );
    let home = page(&shell, "Home");
    click(&one(
        &shell,
        &home,
        &first_need(&shell),
        AccessibleRole::Button,
    ));
    assert!(w.get_page_switching(), "the conversation fades in");
    advance(100);
    assert!(w.get_page_switching(), "still fading at 100 ms of 150 ms");
    advance(80);
    assert!(
        !w.get_page_switching(),
        "done after the 150 ms page-switch token"
    );

    // Under reduced motion the switch is the 120 ms fade.
    w.global::<Theme>().set_reduced_motion(true);
    shell.back();
    advance(0);
    assert!(w.get_page_switching());
    advance(100);
    assert!(w.get_page_switching());
    advance(40);
    assert!(
        !w.get_page_switching(),
        "done after the 120 ms reduced-motion fade"
    );
    // A refresh that leaves the page as it was animates nothing.
    shell.refresh();
    advance(0);
    assert!(!w.get_page_switching());
}

#[test]
fn desktop_home_keeps_the_pointer_sizes() {
    for size in [(1280., 800.), (960., 540.)] {
        let shell = open(size);
        let w = shell.window();
        assert!(!w.get_touch_layout());
        assert_eq!(w.get_page(), ShellPage::Home);
        let home = page(&shell, "Home");
        let line = one(&shell, &home, &first_need(&shell), AccessibleRole::Button);
        assert_eq!(
            line.size().height,
            44.,
            "a Needs you line is the webview's 44 px at {size:?}"
        );
        let alpha = one(&shell, &home, "Alpha", AccessibleRole::Button);
        assert_eq!(
            alpha.size().height,
            38.,
            "a project line is the webview's 38 px at {size:?}"
        );
        let inbox = one(&shell, &home, "Inbox", AccessibleRole::Button);
        assert_eq!(
            inbox.size().height,
            32.,
            "desktop Inbox keeps the webview heading height"
        );
        assert!(
            inbox.size().width < 44.,
            "desktop Inbox does not reserve touch width"
        );
        let heading = one(&shell, &home, "Needs you, 2", AccessibleRole::Text);
        // `.home`: 24 px above the first section and at the sides.
        assert_eq!(
            heading.absolute_position().y - home.absolute_position().y,
            24.
        );
        assert_eq!(line.absolute_position().x - home.absolute_position().x, 24.);
        click(&line);
        settle();
        assert_eq!(shell.href(), "/m/local/t/t3");
    }
}

#[test]
fn the_phone_composer_is_pinned_multiline_with_its_team_head_and_touch_controls() {
    let shell = open(PHONE);
    shell.open_href("/m/local/t/t3");
    settle();
    let conversation = page(&shell, "Conversation");
    let composer = one(&shell, &conversation, "Composer", AccessibleRole::Groupbox);
    let c = composer.absolute_position();
    // `.dock` on the phone: 12 px at each side, pinned to the foot of the page.
    assert_eq!(c.x, 12.);
    assert_eq!(composer.size().width, PHONE.0 - 24.);
    assert!(c.y + composer.size().height <= PHONE.1);
    assert!(c.y > PHONE.1 / 2., "the composer stays at the foot");
    // The head says the question waits; the field is multiline and tall enough for two lines.
    one(&shell, &composer, "Workers now", AccessibleRole::Groupbox);
    one(
        &shell,
        &composer,
        conversation::WAITING,
        AccessibleRole::Text,
    );
    let field = one(&shell, &composer, "Message", AccessibleRole::TextInput);
    assert!(
        field.size().height >= 48.,
        "the writing area keeps its multiline height"
    );
    // The bar: Attach, Voice, the route and the round send control, touch sized.
    for label in ["Attach files", "Voice input", "Send message"] {
        let control = one(&shell, &composer, label, AccessibleRole::Button);
        assert_eq!(
            (control.size().width, control.size().height),
            (44., 44.),
            "{label}"
        );
        assert_eq!(control.accessible_enabled(), Some(false));
    }
    let send = one(&shell, &composer, "Send message", AccessibleRole::Button);
    assert!(send.absolute_position().x + 44. <= c.x + composer.size().width);
    // The painted circle is the enlarged 44 px too (deviation 10 enlarges the visible
    // control, not only its hit area), centred on the reserved 44 px.
    let circles: Vec<_> =
        ElementHandle::find_by_element_id(shell.window(), "Composer::send-circle")
            .filter(|circle| laid_out(&shell, circle))
            .collect();
    assert_eq!(circles.len(), 1, "one painted Send circle");
    let circle = &circles[0];
    assert_eq!((circle.size().width, circle.size().height), (44., 44.));
    let (at, hit) = (circle.absolute_position(), send.absolute_position());
    let centre = |x: f32, y: f32| (x + 22., y + 22.);
    assert_eq!(
        centre(at.x, at.y),
        centre(hit.x, hit.y),
        "centred on the hit area"
    );
    // The choices keep the touch size and a 16 px question inset.
    let option = one(
        &shell,
        &conversation,
        "Keep them in the tasks table",
        AccessibleRole::RadioButton,
    );
    assert!(option.size().height >= 44.);
}
