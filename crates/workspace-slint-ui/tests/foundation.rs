//! Exercises the native kit through Slint's clock, window and input dispatch.

use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{Color, ComponentHandle, LogicalPosition};
use std::time::Duration;
use workspace_slint_ui::{new_window, set_dark_theme};

slint::slint! {
    #[edition = "1.19"]
    import { FocusLine, InputModality, InputScope, Metrics, MotionKind, MotionMode,
             MotionTokens, MotionTransition, PointerTracker, PressedControlBar,
             ReplyLoader, StatusKind, StatusLabel, Theme, WorkingLoader }
        from "../ui/design_system.slint";
    export { InputModality, MotionKind, MotionMode, MotionTokens, Theme }

    export component FoundationFixture inherits Window {
        width: 200px;
        height: 100px;
        in-out property <float> endpoint: 0.25;
        in-out property <int> revision: 3;
        in-out property <MotionKind> motion-kind: MotionKind.board-crossing;
        in-out property <bool> in-view: true;
        in-out property <bool> pending: false;
        out property <float> progress: motion.progress;
        out property <float> value: motion.value;
        out property <float> travel: motion.travel-value;
        out property <bool> running: motion.running;
        out property <MotionMode> motion-mode: motion.mode;
        out property <duration> motion-duration: motion.duration;
        out property <bool> focus-shown: line.shown;
        out property <bool> placed-focus-shown: placed-line.shown;
        out property <float> quarter-easing: MotionTokens.ease-in-out(0.25);
        out property <bool> bar-shown: bar.shown;
        out property <length> bar-width: bar.width;
        out property <length> bar-height: bar.height;
        out property <length> sweep-offset: bar.sweep-offset;
        out property <int> reply-step: reply.step;
        out property <int> working-step: working.step;
        out property <float> reply-alpha: reply.alpha;
        out property <float> working-alpha: working.alpha;
        out property <length> default-end-padding: Metrics.scroll-end-padding(Metrics.inset, Metrics.scroll-track);
        out property <length> narrow-end-padding: Metrics.scroll-end-padding(Metrics.inset, Metrics.narrow-scroll-track);
        out property <length> touch-size: Metrics.control-touch;
        out property <string> status-word: status.displayed-label;
        callback place-focus();

        motion := MotionTransition {
            kind: root.motion-kind;
            target: root.endpoint;
            revision: root.revision;
            in-view: root.in-view;
        }

        forward-focus: input-scope;
        PointerTracker { }
        input-scope := InputScope {
            focus-target := FocusScope {
                x: 10px;
                y: 10px;
                width: 100px;
                height: 30px;
                focus-on-click: false;
            }
            line := FocusLine {
                x: focus-target.x;
                y: focus-target.y;
                width: focus-target.width;
                height: focus-target.height;
                focused: focus-target.has-focus;
            }
            placed-target := FocusScope {
                x: 10px;
                y: 40px;
                width: 100px;
                height: 10px;
                focus-on-click: false;
                focus-on-tab-navigation: false;
            }
            placed-line := FocusLine {
                x: placed-target.x;
                y: placed-target.y;
                width: placed-target.width;
                height: placed-target.height;
                focused: placed-target.has-focus;
            }
        }
        place-focus => {
            placed-target.focus();
            placed-line.request-on-open();
        }

        bar := PressedControlBar {
            x: 10px;
            y: 50px;
            width: 80px;
            height: Metrics.control-standard;
            pending: root.pending;
            in-view: root.in-view;
        }
        reply := ReplyLoader {
            x: 100px; y: 50px; pending: root.pending; in-view: root.in-view;
        }
        working := WorkingLoader {
            x: 120px; y: 50px; pending: root.pending; in-view: root.in-view;
        }
        status := StatusLabel { x: 10px; y: 80px; kind: StatusKind.warning; }
    }
}

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn fixture() -> FoundationFixture {
    init_no_event_loop();
    let fixture = FoundationFixture::new().unwrap();
    let weak = fixture.as_weak();
    fixture.global::<MotionTokens>().on_window_hidden(move || {
        weak.upgrade()
            .is_none_or(|fixture| !fixture.window().is_visible() || fixture.window().is_minimized())
    });
    fixture.show().unwrap();
    advance(0);
    fixture
}

#[test]
fn theme_switch_updates_canvas_strip_and_syntax_together() {
    init_no_event_loop();
    let window = new_window();
    let theme = window.global::<workspace_slint_ui::Theme>();
    assert_eq!(theme.get_canvas(), Color::from_rgb_u8(0x1b, 0x1a, 0x18));
    assert_eq!(theme.get_tab_strip(), Color::from_rgb_u8(0x13, 0x12, 0x10));
    assert_eq!(
        theme.get_syntax_keyword(),
        Color::from_rgb_u8(0xc3, 0xae, 0xea)
    );

    set_dark_theme(&window, false);
    assert_eq!(theme.get_canvas(), Color::from_rgb_u8(0xf8, 0xf7, 0xf3));
    assert_eq!(theme.get_tab_strip(), Color::from_rgb_u8(0xe6, 0xe2, 0xd9));
    assert_eq!(
        theme.get_syntax_keyword(),
        Color::from_rgb_u8(0x73, 0x47, 0xaf)
    );
    set_dark_theme(&window, true);
    assert_eq!(theme.get_canvas(), Color::from_rgb_u8(0x1b, 0x1a, 0x18));
}

#[test]
fn metrics_reserve_the_scroll_track_and_status_has_a_word() {
    let ui = fixture();
    assert_eq!(ui.get_default_end_padding(), 1.0);
    assert_eq!(ui.get_narrow_end_padding(), 4.0);
    assert_eq!(ui.get_touch_size(), 44.0);
    assert_eq!(ui.get_status_word(), "Warning");
}

#[test]
fn board_moves_only_after_value_changes_and_takes_280_ms() {
    let ui = fixture();
    assert_eq!(ui.get_motion_duration(), 280);
    assert!((ui.get_quarter_easing() - 0.129_162).abs() < 0.000_1);
    assert_eq!(ui.get_value(), 0.25);
    assert!(!ui.get_running());
    ui.set_endpoint(0.25);
    ui.set_revision(3);
    advance(50);
    assert!(!ui.get_running());

    ui.set_endpoint(1.0);
    advance(0);
    assert!(ui.get_running());
    assert_eq!(ui.get_travel(), 0.25);
    advance(140);
    assert!((ui.get_travel() - 0.625).abs() < 0.001);
    ui.set_endpoint(1.0);
    advance(139);
    assert!(ui.get_running());
    advance(1);
    assert!(!ui.get_running());
    assert_eq!(ui.get_travel(), 1.0);

    // Replacing displayed content at the same endpoint may cross-fade.
    ui.set_motion_kind(MotionKind::Status);
    ui.set_revision(4);
    advance(0);
    assert!(ui.get_running());
    assert_eq!(ui.get_motion_mode(), MotionMode::Fade);
    assert_eq!(ui.get_progress(), 0.0);
}

#[test]
fn reduced_motion_disables_board_travel_and_keeps_dialog_fade() {
    let ui = fixture();
    ui.global::<Theme>().set_reduced_motion(true);
    ui.set_endpoint(0.8);
    advance(0);
    assert_eq!(ui.get_motion_mode(), MotionMode::None);
    assert_eq!(ui.get_travel(), 0.8);
    assert!(!ui.get_running());

    ui.set_motion_kind(MotionKind::Dialog);
    ui.set_endpoint(0.0);
    advance(0);
    assert_eq!(ui.get_motion_mode(), MotionMode::Fade);
    assert_eq!(ui.get_travel(), 0.0);
    assert_eq!(ui.get_value(), 0.8);
    advance(60);
    assert!((ui.get_value() - 0.4).abs() < 0.001);
    advance(60);
    assert!(!ui.get_running());
    assert_eq!(ui.get_value(), 0.0);
}

#[test]
fn hidden_window_freezes_transition_then_resumes_without_catch_up() {
    let ui = fixture();
    ui.set_endpoint(1.0);
    advance(0);
    advance(80);
    let at_hide = ui.get_progress();
    assert!(at_hide > 0.0 && at_hide < 1.0);

    ui.hide().unwrap();
    advance(1_000);
    assert_eq!(ui.get_progress(), at_hide);
    ui.show().unwrap();
    advance(100);
    assert_eq!(ui.get_progress(), at_hide);
    advance(100);
    assert!(ui.get_progress() > at_hide && ui.get_progress() < 1.0);
    advance(100);
    assert_eq!(ui.get_progress(), 1.0);
}

fn pointer_down(ui: &FoundationFixture) {
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: LogicalPosition::new(175.0, 40.0),
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: LogicalPosition::new(175.0, 40.0),
        button: PointerEventButton::Left,
    });
}

#[test]
fn keyboard_and_placed_focus_show_the_line_until_pointer_down() {
    let ui = fixture();
    assert!(!ui.get_focus_shown());
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "\t".into() });
    assert!(ui.get_focus_shown());
    pointer_down(&ui);
    assert!(!ui.get_focus_shown());

    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
    assert!(!ui.get_focus_shown());
    ui.invoke_place_focus();
    assert!(!ui.get_focus_shown());
    assert!(ui.get_placed_focus_shown());
    pointer_down(&ui);
    assert!(!ui.get_placed_focus_shown());
}

#[test]
fn pending_delay_excludes_offscreen_and_suspended_time() {
    let ui = fixture();
    ui.set_pending(true);
    advance(0);
    advance(75);
    let at_pause = ui.get_reply_step();
    let alpha_at_pause = ui.get_reply_alpha();
    assert!(at_pause > 0);
    assert!(!ui.get_bar_shown());

    ui.set_in_view(false);
    advance(0);
    advance(1_000);
    assert_eq!(ui.get_reply_step(), at_pause);
    assert!(!ui.get_bar_shown());

    ui.global::<MotionTokens>().set_suspended(true);
    ui.set_in_view(true);
    advance(0);
    advance(1_000);
    assert_eq!(ui.get_reply_step(), at_pause);
    assert!(!ui.get_bar_shown());

    ui.global::<MotionTokens>().set_suspended(false);
    advance(0);
    advance(74);
    assert!(!ui.get_bar_shown());
    advance(1);
    assert!(ui.get_bar_shown());
    assert!(ui.get_reply_alpha() < alpha_at_pause);
}

#[test]
fn pending_gallery_preview_is_fixed_without_running_a_live_timer() {
    let ui = fixture();
    ui.global::<MotionTokens>().set_preview_time(225);
    assert!(!ui.get_bar_shown());
    assert_eq!(ui.get_reply_step(), 0);

    ui.set_pending(true);
    advance(0);
    assert!(ui.get_bar_shown());
    let frame = (
        ui.get_sweep_offset(),
        ui.get_reply_step(),
        ui.get_working_step(),
    );
    assert!(frame.1 > frame.2);
    assert!(ui.get_reply_alpha() < ui.get_working_alpha());
    advance(1_000);
    assert_eq!(
        frame,
        (
            ui.get_sweep_offset(),
            ui.get_reply_step(),
            ui.get_working_step()
        )
    );
}

#[test]
fn pending_bar_has_a_delay_and_sweep_and_preserves_geometry() {
    let ui = fixture();
    let box_size = (ui.get_bar_width(), ui.get_bar_height());
    ui.set_pending(true);
    advance(0);
    advance(149);
    assert!(!ui.get_bar_shown());
    advance(1);
    assert!(ui.get_bar_shown());
    let start = ui.get_sweep_offset();
    advance(75);
    assert!(ui.get_sweep_offset() > start);
    assert!(ui.get_reply_step() > ui.get_working_step());
    ui.global::<Theme>().set_reduced_motion(true);
    assert_eq!(ui.get_sweep_offset(), 0.0);
    assert_eq!(ui.get_reply_step(), 0);
    assert!((ui.get_reply_alpha() - 0.85).abs() < 0.001);
    ui.set_pending(false);
    advance(0);
    assert!(!ui.get_bar_shown());
    assert_eq!((ui.get_bar_width(), ui.get_bar_height()), box_size);

    ui.set_pending(true);
    advance(0);
    advance(75);
    ui.set_pending(false);
    advance(100);
    assert!(!ui.get_bar_shown());
}
