//! Drives the Concept E skeleton through Slint's testing backend and its `ElementHandle`
//! queries, the way later screens will be tested without a display.

use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use slint::ComponentHandle;
use workspace_slint_ui::{message_count, new_window, set_reduced_motion, Theme};

fn only(window: &workspace_slint_ui::ConceptEWindow, label: &str) -> ElementHandle {
    let mut found: Vec<ElementHandle> = ElementHandle::find_by_accessible_label(window, label).collect();
    assert_eq!(found.len(), 1, "exactly one element is labelled {label:?}");
    found.remove(0)
}

#[test]
fn composer_send_appends_a_message_and_clears_the_draft() {
    i_slint_backend_testing::init_no_event_loop();
    let window = new_window();
    window.show().unwrap();

    let field = only(&window, "Message");
    assert_eq!(field.accessible_role(), Some(AccessibleRole::TextInput));
    window.set_draft("hello from the testing backend".into());
    assert_eq!(
        field.accessible_value().as_deref(),
        Some("hello from the testing backend")
    );

    only(&window, "Send").invoke_accessible_default_action();
    assert_eq!(message_count(&window), 1);
    assert_eq!(window.get_draft(), "");
    assert_eq!(
        ElementHandle::find_by_accessible_label(&window, "hello from the testing backend").count(),
        1
    );

    // An empty or blank draft is ignored.
    window.set_draft("   ".into());
    only(&window, "Send").invoke_accessible_default_action();
    assert_eq!(message_count(&window), 1);
}

#[test]
fn title_band_buttons_are_accessible_and_emit_their_requests() {
    i_slint_backend_testing::init_no_event_loop();
    let window = new_window();
    window.show().unwrap();

    for label in ["Minimize", "Maximize", "Close"] {
        let button = only(&window, label);
        assert_eq!(button.accessible_role(), Some(AccessibleRole::Button), "{label}");
    }

    let weak = window.as_weak();
    window.on_maximize_requested(move || {
        let window = weak.upgrade().unwrap();
        window.set_window_maximized(!window.get_window_maximized());
    });
    only(&window, "Maximize").invoke_accessible_default_action();
    assert!(window.get_window_maximized());
    // The same button now offers Restore.
    only(&window, "Restore").invoke_accessible_default_action();
    assert!(!window.get_window_maximized());
    assert_eq!(ElementHandle::find_by_accessible_label(&window, "Maximize").count(), 1);
}

#[test]
fn reduced_motion_zeroes_the_shared_motion_duration() {
    i_slint_backend_testing::init_no_event_loop();
    let window = new_window();
    assert_eq!(window.global::<Theme>().get_motion(), 150);
    set_reduced_motion(&window, true);
    assert_eq!(window.global::<Theme>().get_motion(), 0);
}
