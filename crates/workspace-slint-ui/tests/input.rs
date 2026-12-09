//! Text input, selection, click, accessible-label lookup and reduced-motion behaviour through
//! Slint's testing backend (no display). These are the checks later screens reuse; real IME,
//! clipboard, file drop and AT-SPI are covered by the scripted spikes under
//! `.design-evidence/s01/input/`.

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery, MotionPreference};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize};
use std::time::Duration;
use workspace_slint_ui::{new_window, ConceptEWindow};

slint::slint! {
    #[edition = "1.19"]

    export component Notes inherits Window {
        in-out property <string> body: "alpha\nbeta\ngamma";
        out property <int> anchor: body-input.anchor-position-byte-offset;
        out property <int> cursor: body-input.cursor-position-byte-offset;
        out property <bool> selecting: body-input.has-selection;
        width: 300px;
        height: 200px;
        public function place-cursor(at: int) {
            body-input.focus();
            body-input.set-selection-offsets(at, at);
        }
        body-input := TextInput {
            single-line: false;
            wrap: word-wrap;
            accessible-label: "Body";
            text <=> root.body;
        }
    }

    export component Fader inherits Window {
        in-out property <bool> on: false;
        out property <float> level: on ? 100 : 0;
        animate level {
            duration: 1000ms;
        }
        width: 10px;
        height: 10px;
    }
}

fn press(window: &slint::Window, key: impl Into<slint::SharedString>) {
    let text = key.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

/// Types text through key events, the path a hardware keyboard takes.
fn type_text(window: &slint::Window, text: &str) {
    for ch in text.chars() {
        press(window, ch.to_string());
    }
}

fn hold(window: &slint::Window, modifier: Key, keys: &[Key]) {
    window.dispatch_event(WindowEvent::KeyPressed {
        text: modifier.into(),
    });
    for key in keys {
        press(window, *key);
    }
    window.dispatch_event(WindowEvent::KeyReleased {
        text: modifier.into(),
    });
}

/// A pointer click at the centre of an element, the way a mouse or touch tap arrives.
fn click(window: &slint::Window, element: &ElementHandle) {
    let position = element.absolute_position();
    let size = element.size();
    let position = LogicalPosition::new(
        position.x + size.width / 2.0,
        position.y + size.height / 2.0,
    );
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: slint::platform::PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: slint::platform::PointerEventButton::Left,
    });
}

fn only(window: &ConceptEWindow, label: &str) -> ElementHandle {
    let mut found: Vec<ElementHandle> =
        ElementHandle::find_by_accessible_label(window, label).collect();
    assert_eq!(found.len(), 1, "exactly one element is labelled {label:?}");
    found.remove(0)
}

#[test]
fn typing_into_the_composer_reaches_the_draft_and_enter_sends() {
    i_slint_backend_testing::init_no_event_loop();
    let window = new_window();
    window.show().unwrap();
    window.window().set_size(PhysicalSize::new(1100, 720));

    // The composer's TextInput sits inside the labelled "Message" field: click it to focus it.
    let text_input = ElementHandle::find_by_element_type_name(&window, "TextInput")
        .next()
        .expect("the composer has a TextInput");
    click(window.window(), &text_input);
    type_text(window.window(), "héllo Ж");
    assert_eq!(window.get_draft(), "héllo Ж");
    assert_eq!(
        only(&window, "Message").accessible_value().as_deref(),
        Some("héllo Ж")
    );

    press(window.window(), Key::Return);
    assert_eq!(window.get_draft(), "");
    assert_eq!(
        ElementHandle::find_by_accessible_label(&window, "héllo Ж").count(),
        1,
        "the sent message is a labelled row"
    );
}

#[test]
fn clicking_a_title_band_button_emits_its_request() {
    i_slint_backend_testing::init_no_event_loop();
    let window = new_window();
    window.show().unwrap();
    window.window().set_size(PhysicalSize::new(1100, 720));
    let closed = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = closed.clone();
    window.on_close_requested(move || counter.set(counter.get() + 1));

    click(window.window(), &only(&window, "Close"));
    assert_eq!(
        closed.get(),
        1,
        "a pointer click on Close emits close-requested once"
    );
}

#[test]
fn accessible_roles_and_labels_are_queryable() {
    i_slint_backend_testing::init_no_event_loop();
    let window = new_window();
    window.show().unwrap();

    let buttons = ElementQuery::from_root(&window)
        .match_descendants()
        .match_accessible_role(AccessibleRole::Button)
        .find_all();
    // A query can reach one element through several ancestor paths: compare the distinct labels.
    let labels: std::collections::BTreeSet<String> = buttons
        .iter()
        .filter_map(|b| b.accessible_label())
        .map(|l| l.to_string())
        .collect();
    assert_eq!(
        labels.into_iter().collect::<Vec<_>>(),
        ["Close", "Maximize", "Minimize", "Send"]
    );
    // The sidebar's visible "Tasks" Text is a second element with the same label: the list is
    // the one with the list role.
    assert!(
        ElementHandle::find_by_accessible_label(&window, "Tasks")
            .any(|e| e.accessible_role() == Some(AccessibleRole::List)),
        "the sidebar is exposed as a list named Tasks"
    );
    assert_eq!(
        only(&window, "Task title").accessible_role(),
        Some(AccessibleRole::Text)
    );
    assert_eq!(
        only(&window, "Message").accessible_role(),
        Some(AccessibleRole::TextInput)
    );
}

#[test]
fn multi_line_selection_through_the_keyboard_and_accessibility_offsets() {
    i_slint_backend_testing::init_no_event_loop();
    let window = Notes::new().unwrap();
    window.show().unwrap();

    // alpha=0..5, '\n'=5, beta=6..10, '\n'=10, gamma=11..16 (byte offsets).
    window.invoke_place_cursor(0);
    assert_eq!(
        (
            window.get_anchor(),
            window.get_cursor(),
            window.get_selecting()
        ),
        (0, 0, false)
    );
    hold(
        window.window(),
        Key::Shift,
        &[Key::DownArrow, Key::DownArrow],
    );
    assert_eq!(
        (window.get_anchor(), window.get_cursor()),
        (0, 11),
        "shift+Down twice selects two lines"
    );
    assert!(window.get_selecting());
    hold(window.window(), Key::Shift, &[Key::End]);
    assert_eq!(
        (window.get_anchor(), window.get_cursor()),
        (0, 16),
        "shift+End extends to the end of line three"
    );

    // A screen reader or the real-input gate sets the selection through the accessible offsets.
    let body = ElementHandle::find_by_accessible_label(&window, "Body")
        .next()
        .unwrap();
    assert_eq!(body.accessible_role(), Some(AccessibleRole::TextInput));
    body.set_accessible_selection_offsets(2, 8);
    assert_eq!((window.get_anchor(), window.get_cursor()), (2, 8));
    assert_eq!(
        body.accessible_value().as_deref(),
        Some("alpha\nbeta\ngamma")
    );

    // Typing over a multi-line selection replaces all of it.
    type_text(window.window(), "X");
    assert_eq!(
        window.get_body(),
        "alXta\ngamma",
        "bytes 2..8 (\"pha\\nbe\") are replaced"
    );
}

#[test]
fn slint_honours_the_reduced_motion_preference_for_animations() {
    i_slint_backend_testing::init_integration_test_with_mock_time();
    let window = Fader::new().unwrap();
    window.show().unwrap();

    // Default: the level eases towards its target over the animation's second. (Properties are
    // lazy: read once so the change below has a previous value to animate from.)
    assert_eq!(window.get_level(), 0.0);
    window.set_on(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let halfway = window.get_level();
    assert!(
        (10.0..90.0).contains(&halfway),
        "animating, halfway value {halfway}"
    );
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
    assert_eq!(window.get_level(), 100.0);

    // Reduced: the same change goes straight to its target, no host code involved.
    i_slint_backend_testing::set_motion_preference(MotionPreference::Reduced);
    window.set_on(false);
    assert_eq!(
        window.get_level(),
        0.0,
        "reduced motion skips the animation"
    );
    window.set_on(true);
    assert_eq!(window.get_level(), 100.0);
}
