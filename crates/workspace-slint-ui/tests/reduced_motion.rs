//! Exercise the desktop's startup and live update path with a controlled source.

use slint::ComponentHandle;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};
use workspace_slint_ui::reduced_motion::{apply_and_watch_from, STARTUP_BUDGET};
use workspace_slint_ui::{ConceptEWindow, MotionKind, MotionMode, MotionTokens, Theme};

fn assert_preference(window: &ConceptEWindow, reduced: bool) {
    let (duration, mode) = if reduced {
        (0, MotionMode::None)
    } else {
        (150, MotionMode::Travel)
    };
    assert_eq!(window.global::<Theme>().get_reduced_motion(), reduced);
    assert_eq!(window.global::<Theme>().get_motion(), duration);
    assert_eq!(
        window
            .global::<MotionTokens>()
            .invoke_mode(MotionKind::BoardCrossing),
        mode,
    );
}

#[test]
fn absent_portal_starts_with_full_motion() {
    i_slint_backend_testing::init_no_event_loop();
    let window = ConceptEWindow::new().unwrap();
    workspace_slint_ui::set_reduced_motion(&window, true);
    apply_and_watch_from(&window, STARTUP_BUDGET, |publish| {
        publish(None);
    });
    assert_preference(&window, false);
}

#[test]
fn responsive_portal_applies_initial_preference_before_show() {
    i_slint_backend_testing::init_no_event_loop();
    let window = ConceptEWindow::new().unwrap();
    apply_and_watch_from(&window, STARTUP_BUDGET, |publish| {
        publish(Some(true));
    });
    assert_preference(&window, true);
}

#[test]
fn silent_portal_does_not_block_show_and_late_reply_and_updates_reach_event_loop() {
    i_slint_backend_testing::init_integration_test_with_system_time();
    let window = ConceptEWindow::new().unwrap();
    let (release, withheld) = channel();
    let weak = window.as_weak();
    let start = Instant::now();
    apply_and_watch_from(&window, STARTUP_BUDGET, move |publish| {
        // The source cannot return its initial value until after the window is shown.
        if withheld.recv().is_err() {
            return;
        }
        // The late initial reply requests reduced motion. Two updates switch
        // it off and on again. Queue each assertion after its UI update.
        for reduced in [true, false, true] {
            assert!(publish(Some(reduced)));
            weak.clone()
                .upgrade_in_event_loop(move |window| assert_preference(&window, reduced))
                .unwrap();
        }
        slint::quit_event_loop().unwrap();
    });
    let elapsed = start.elapsed();
    assert!(elapsed >= STARTUP_BUDGET && elapsed < STARTUP_BUDGET + Duration::from_secs(1));
    assert_preference(&window, false);
    window.show().unwrap();
    assert!(window.window().is_visible());
    release.send(()).unwrap();

    // If event-loop delivery stalls, fail rather than hanging the test process.
    slint::Timer::single_shot(Duration::from_secs(2), || {
        panic!("motion updates not delivered")
    });
    slint::run_event_loop_until_quit().unwrap();
    assert_preference(&window, true);
    window.hide().unwrap();
}
