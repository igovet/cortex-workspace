//! Drives the Concept E skeleton through Slint's testing backend and its `ElementHandle`
//! queries, the way later screens will be tested without a display.

use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use slint::ComponentHandle;
use workspace_slint_ui::{message_count, new_window, MotionKind, MotionMode, MotionTokens, Theme};

fn only(window: &workspace_slint_ui::ConceptEWindow, label: &str) -> ElementHandle {
    let mut found: Vec<ElementHandle> =
        ElementHandle::find_by_accessible_label(window, label).collect();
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
        assert_eq!(
            button.accessible_role(),
            Some(AccessibleRole::Button),
            "{label}"
        );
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
    assert_eq!(
        ElementHandle::find_by_accessible_label(&window, "Maximize").count(),
        1
    );
}

#[test]
fn reduced_motion_zeroes_the_shared_motion_duration() {
    i_slint_backend_testing::init_no_event_loop();
    let window = new_window();
    assert_eq!(window.global::<Theme>().get_motion(), 150);
    workspace_slint_ui::set_reduced_motion(&window, true);
    assert!(window.global::<Theme>().get_reduced_motion());
    assert_eq!(
        window
            .global::<MotionTokens>()
            .invoke_mode(MotionKind::BoardCrossing),
        MotionMode::None
    );
    assert_eq!(
        window
            .global::<MotionTokens>()
            .invoke_mode(MotionKind::Dialog),
        MotionMode::Fade
    );
    assert_eq!(window.global::<Theme>().get_motion(), 0);
    workspace_slint_ui::set_reduced_motion(&window, false);
    assert!(!window.global::<Theme>().get_reduced_motion());
    assert_eq!(
        window
            .global::<MotionTokens>()
            .invoke_mode(MotionKind::BoardCrossing),
        MotionMode::Travel
    );
    assert_eq!(window.global::<Theme>().get_motion(), 150);
}

// Run explicitly with GSETTINGS_BACKEND=keyfile, XDG_CURRENT_DESKTOP=GNOME,
// and XDG_CONFIG_HOME set to the command's private scratch directory.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires GIO, the GNOME schema and a disposable keyfile backend"]
fn gnome_text_scale_reads_initial_value_and_follows_changes() {
    use slint::{Timer, TimerMode};
    use std::{env, process::Command, time::Duration};
    use workspace_slint_ui::Typography;

    assert_eq!(env::var("GSETTINGS_BACKEND").as_deref(), Ok("keyfile"));
    let scratch = env::var_os("CORTEX_COMMAND_TMPDIR").expect("private command scratch");
    assert_eq!(env::var_os("XDG_CONFIG_HOME").as_ref(), Some(&scratch));
    assert_eq!(env::var("XDG_CURRENT_DESKTOP").as_deref(), Ok("GNOME"));

    fn set_scale(value: &str) {
        let status = Command::new("gsettings")
            .args([
                "set",
                "org.gnome.desktop.interface",
                "text-scaling-factor",
                value,
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }

    set_scale("1.25");
    i_slint_backend_testing::init_integration_test_with_system_time();
    let window = new_window();
    let weak = window.as_weak();
    let timer = Timer::default();
    let saw_initial = std::cell::Cell::new(false);
    timer.start(TimerMode::Repeated, Duration::from_millis(10), move || {
        let window = weak.upgrade().unwrap();
        match window.global::<Typography>().get_text_scale() {
            1.25 if !saw_initial.replace(true) => set_scale("1.5"),
            1.5 if saw_initial.get() => slint::quit_event_loop().unwrap(),
            _ => {}
        }
    });
    let watchdog_window = window.as_weak();
    Timer::single_shot(Duration::from_secs(3), move || {
        let window = watchdog_window.upgrade().unwrap();
        panic!(
            "GNOME initial scale or later change not delivered; current scale is {}",
            window.global::<Typography>().get_text_scale()
        );
    });
    slint::run_event_loop_until_quit().unwrap();
    assert_eq!(window.global::<Typography>().get_text_scale(), 1.5);
}
