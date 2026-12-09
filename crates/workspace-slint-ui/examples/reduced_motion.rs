//! Spike: desktop reduced-motion detection through the settings portal, and how the value
//! reaches the Slint `Theme` global.
//!
//! ```text
//! cargo run --locked --offline -p workspace-slint-ui --features portal --example reduced_motion
//! SPIKE_WATCH_MS=20000 ... --example reduced_motion   # keep running and follow live changes
//! ```
//!
//! The example is read-only: it calls `org.freedesktop.portal.Settings.Read` and listens for
//! `SettingChanged`. It never writes a setting. It runs on the testing backend (no window), so
//! it needs neither a display nor a renderer.

use slint::ComponentHandle;
use std::time::Duration;
use workspace_slint_ui::{new_window, reduced_motion, Theme};

fn main() {
    i_slint_backend_testing::init_integration_test_with_system_time();
    let window = new_window();
    let theme = window.global::<Theme>();
    println!(
        "before: reduced-motion={} motion={}ms",
        theme.get_reduced_motion(),
        theme.get_motion()
    );

    match reduced_motion::read_portal() {
        Ok(Some(reduced)) => println!(
            "portal Read({}/{} and {}/{}) => reduced={reduced}",
            reduced_motion::NAMESPACE,
            reduced_motion::KEY,
            reduced_motion::FALLBACK_NAMESPACE,
            reduced_motion::FALLBACK_KEY
        ),
        Ok(None) => println!("portal gave no usable answer for either key"),
        Err(err) => println!("portal read failed: {err}"),
    }
    reduced_motion::apply_and_watch(&window);
    let theme = window.global::<Theme>();
    println!(
        "after apply: reduced-motion={} motion={}ms",
        theme.get_reduced_motion(),
        theme.get_motion()
    );

    if let Some(ms) = std::env::var("SPIKE_WATCH_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        let weak = window.as_weak();
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(500),
            move || {
                if let Some(window) = weak.upgrade() {
                    let theme = window.global::<Theme>();
                    println!(
                        "watch: reduced-motion={} motion={}ms",
                        theme.get_reduced_motion(),
                        theme.get_motion()
                    );
                }
            },
        );
        slint::Timer::single_shot(Duration::from_millis(ms), || {
            slint::quit_event_loop().ok();
        });
        slint::run_event_loop_until_quit().expect("run the event loop");
    }
}
