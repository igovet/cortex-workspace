use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleLiveness, AccessibleRole, ElementHandle,
    ElementQuery,
};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};
use std::time::Duration;

slint::slint! {
    #[edition = "1.19"]
    import {
        AboutSlint, ButtonVariant, ControlSize, KitAnnouncement, KitBadge, KitButton, KitCard, KitCheckbox,
        KitEmpty, KitField, KitIconButton, KitLabeledField, KitLoading, KitLoadingBar, KitPick,
        KitRadioCard, KitRow, KitSegmented, KitSettingsForm, KitSettingsRow, KitSettingsSection,
        KitSkeleton, KitStepper, KitSwitch, KitToggleChip, KitTouchRow, KitTouchSlot, SkeletonKind
    } from "../ui/kit/controls/index.slint";
    import { InputScope, InputModality } from "../ui/focus.slint";
    import { Typography, Theme } from "../ui/tokens.slint";
    export { InputModality, Typography, Theme }
    export component PrimitiveFixture inherits Window {
        width: 420px; height: 900px;
        in-out property <bool> action-available: false;
        in-out property <string> error;
        in-out property <string> announcement;
        out property <int> empty-actions: count;
        out property <int> card-actions: card-count;
        out property <int> footer-actions: footer-count;
        private property <int> count;
        private property <int> card-count;
        private property <int> footer-count;
        VerticalLayout {
            alignment: start;
            KitCard {
                title: "Check results"; badge: "Task"; show-footer: true; activatable: true;
                activated => { root.card-count += 1; }
                KitIconButton {
                    label: "Inspect"; icon: "i"; size: ControlSize.small;
                    activated => { root.footer-count += 1; }
                }
            }
            KitRow { title: "Workspace"; detail: "Details"; }
            KitSettingsForm {
                KitSettingsSection {
                    title: "Preferences";
                    KitSettingsRow { title: "Limits"; first: true;
                        KitStepper { label: "Workers"; value: 3; maximum: 3; }
                    }
                    KitLabeledField { label: "Endpoint"; placeholder: "URL"; error: root.error; }
                    KitSegmented { label: "Format"; options: [{ id: "text", label: "Text" }]; current-id: "text"; }
                    KitRadioCard { title: "Automatic"; detail: "Uses the host"; }
                    KitToggleChip { label: "Light"; pressed: true; }
                }
            }
            KitAnnouncement { message: root.announcement; }
            KitEmpty { message: "There are no results."; action-label: "Reload"; action-available: root.action-available;
                action-requested => { root.count += 1; }
            }
            KitSkeleton { label: "Reading results"; kind: SkeletonKind.strip; }
            KitLoading { label: "Waiting for reply"; }
            KitLoadingBar { label: "Reading version"; }
            AboutSlint { }
        }
    }
    export component ControlsFixture inherits Window {
        width: 300px; height: 300px;
        in-out property <bool> pending: false;
        in-out property <bool> enabled: true;
        in-out property <string> value;
        out property <bool> button-line: button.focus-shown;
        out property <bool> field-focused: field.has-focus;
        out property <bool> checkbox-line: checkbox.focus-shown;
        out property <bool> switch-line: toggle.focus-shown;
        out property <bool> pick-line: pick.focus-shown;
        out property <length> compact-height: compact.height;
        out property <length> compact-hit-height: compact.hit-height;
        out property <int> checked-requests: check-count;
        out property <int> switch-requests: switch-count;
        out property <int> pick-requests: pick-count;
        private property <int> check-count;
        private property <int> switch-count;
        private property <int> pick-count;
        out property <bool> bar: button.bar-shown;
        out property <length> button-height: button.height;
        out property <length> dialog-height: dialog.height;
        out property <length> touch-height: touch.height;
        out property <length> field-height: field.height;
        out property <int> activations: count;
        private property <int> count: 0;
        callback focus-button();
        callback focus-field();
        callback focus-checkbox();
        callback focus-switch();
        callback focus-pick();
        forward-focus: scope;
        scope := InputScope {
            button := KitButton {
                x: 10px; y: 10px; width: 100px;
                label: "Run"; pending: root.pending; enabled: root.enabled;
                activated => { root.count += 1; }
            }
            dialog := KitButton { x: 120px; y: 10px; width: 80px; size: ControlSize.large; label: "Dialog"; variant: ButtonVariant.primary; }
            touch := KitButton { x: 210px; y: 10px; width: 80px; size: ControlSize.large; touch-layout: true; label: "Touch"; }
            field := KitField { x: 10px; y: 70px; width: 200px; label: "Message"; multiline: true; grow-limit: 80px; text <=> root.value; }
            checkbox := KitCheckbox {
                x: 10px; y: 165px; width: 14px; height: 14px; label: "Remember"; checked: true;
                toggled(value) => { if (!value) { root.check-count += 1; } }
            }
            toggle := KitSwitch {
                x: 65px; y: 165px; width: 30px; height: 24px; label: "Sync";
                toggled(value) => { if (value) { root.switch-count += 1; } }
            }
            pick := KitPick {
                x: 125px; y: 165px; width: 140px; label: "Model"; value-text: "Small"; expanded: true;
                open-requested => { root.pick-count += 1; }
            }
            compact := KitButton {
                x: 10px; y: 235px; width: 90px; size: ControlSize.small;
                label: "Touch compact"; touch-layout: true;
                activated => { root.count += 10; }
            }
        }
        focus-button => { button.focus-control(); }
        focus-field => { field.focus-control(); }
        focus-checkbox => { checkbox.focus-control(); }
        focus-switch => { toggle.focus-control(); }
        focus-pick => { pick.focus-control(); }
    }
    // Dense rows at their webview gaps; `touch` switches the whole fixture to a touch layout.
    export component TouchRowsFixture inherits Window {
        width: 420px; height: 600px;
        in-out property <bool> touch: false;
        in-out property <string> last;
        out property <bool> chip-crowded: chip.hit-crowded;
        out property <bool> roomy-chip-crowded: roomy.hit-crowded;
        VerticalLayout {
            alignment: start;
            padding: 24px;
            spacing: 8px;
            // 32 px buttons, 8 px apart (.btn-sm rows).
            KitTouchRow {
                alignment: start; gap: 8px; touch-layout: root.touch;
                for name in ["Ba", "Bb", "Bc"]: KitTouchSlot {
                    gap: 8px; touch-layout: root.touch;
                    KitButton {
                        width: 32px; size: ControlSize.small; label: name; touch-layout: root.touch;
                        activated => { root.last = name; }
                    }
                }
            }
            // .seg: 2 px between segments.
            HorizontalLayout {
                alignment: start;
                KitSegmented {
                    label: "Density"; touch-layout: root.touch; current-id: "s1";
                    options: [{ id: "s1", label: "S1" }, { id: "s2", label: "S2" }, { id: "s3", label: "Segment three" }];
                    selected(id) => { root.last = id; }
                }
            }
            // Icon buttons, 6 px apart.
            KitTouchRow {
                alignment: start; gap: 6px; touch-layout: root.touch;
                for name in ["I1", "I2", "I3"]: KitTouchSlot {
                    gap: 6px; touch-layout: root.touch;
                    KitIconButton { label: name; icon: "i"; touch-layout: root.touch; }
                }
            }
            // Bare checkboxes and a switch, 8 px apart.
            KitTouchRow {
                alignment: start; gap: 8px; touch-layout: root.touch;
                KitTouchSlot { gap: 8px; touch-layout: root.touch; KitCheckbox { label: "C1"; height: self.box-size; touch-layout: root.touch; } }
                KitTouchSlot { gap: 8px; touch-layout: root.touch; KitCheckbox { label: "C2"; height: self.box-size; touch-layout: root.touch; } }
                KitTouchSlot { gap: 8px; touch-layout: root.touch; KitSwitch { label: "W1"; touch-layout: root.touch; } }
            }
            // A mixed row, 8 px apart: a 32 px button, a 44 px icon button, a bare checkbox.
            // Each slot names its neighbours' painted extents, so each gap is reserved from
            // both actual reaches rather than from half the gap on every side.
            KitTouchRow {
                alignment: start; gap: 8px; touch-layout: root.touch;
                KitTouchSlot {
                    gap: 8px; touch-layout: root.touch; next-extent: 44px;
                    KitButton {
                        width: 32px; size: ControlSize.small; label: "M1"; touch-layout: root.touch;
                        activated => { root.last = "M1"; }
                    }
                }
                KitTouchSlot {
                    gap: 8px; touch-layout: root.touch; previous-extent: 32px; next-extent: root.touch ? 22px : 14px;
                    KitIconButton {
                        label: "M2"; icon: "i"; touch-layout: root.touch;
                        activated => { root.last = "M2"; }
                    }
                }
                KitTouchSlot {
                    gap: 8px; touch-layout: root.touch; previous-extent: 44px;
                    KitCheckbox {
                        label: "M3"; height: self.box-size; touch-layout: root.touch;
                        toggled(value) => { root.last = "M3"; }
                    }
                }
            }
            HorizontalLayout {
                alignment: start;
                spacing: 3px;
                padding-top: 12px;
                chip := KitToggleChip { label: "Tight"; touch-layout: root.touch; hit-room-block: 1.5px; }
                roomy := KitToggleChip { label: "Roomy"; touch-layout: root.touch; }
            }
        }
    }
}

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}
fn fixture() -> ControlsFixture {
    init_no_event_loop();
    let ui = ControlsFixture::new().unwrap();
    ui.show().unwrap();
    advance(0);
    ui
}
fn click(ui: &ControlsFixture, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(0);
}
#[test]
fn dimensions_busy_and_disabled() {
    let ui = fixture();
    assert_eq!(
        (
            ui.get_button_height(),
            ui.get_dialog_height(),
            ui.get_touch_height()
        ),
        (28., 32., 44.)
    );
    click(&ui, 20., 20.);
    assert_eq!(ui.get_activations(), 1);
    ui.set_enabled(false);
    click(&ui, 20., 20.);
    assert_eq!(ui.get_activations(), 1);
    ui.set_enabled(true);
    ui.set_pending(true);
    advance(0);
    assert!(!ui.get_bar());
    advance(149);
    assert!(!ui.get_bar());
    advance(1);
    assert!(ui.get_bar());
    assert_eq!(ui.get_button_height(), 28.);
    click(&ui, 20., 20.);
    assert_eq!(ui.get_activations(), 1);
}
#[test]
fn field_grows_to_limit() {
    let ui = fixture();
    let initial = ui.get_field_height();
    ui.set_value("one\ntwo\nthree\nfour\nfive\nsix".into());
    advance(0);
    assert!(ui.get_field_height() > initial);
    assert_eq!(ui.get_field_height(), 80.);
}
fn pointer(ui: &ControlsFixture, x: f32, y: f32, down: bool) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    ui.window().dispatch_event(if down {
        WindowEvent::PointerPressed { position, button }
    } else {
        WindowEvent::PointerReleased { position, button }
    });
    advance(0);
}

fn observe_tab(ui: &ControlsFixture) {
    ui.global::<InputModality>().invoke_observe_key("\t".into());
}

fn assert_no_field_outline(ui: &ControlsFixture) {
    let count_outlines = |id| {
        ElementQuery::from_root(ui)
            .match_descendants()
            .match_id(id)
            .find_first()
            .unwrap()
            .query_descendants()
            .match_inherits("FocusLine")
            .find_all()
            .len()
    };
    assert_eq!(
        count_outlines("ControlsFixture::button"),
        1,
        "positive control for outline discovery"
    );
    assert_eq!(count_outlines("ControlsFixture::field"), 0);
    assert!(
        ui.get_field_focused(),
        "the native editable node still has caret-bearing focus"
    );
}

#[test]
fn keyboard_focus_lines() {
    let ui = fixture();
    click(&ui, 20., 20.);
    assert!(!ui.get_button_line());
    observe_tab(&ui);
    ui.invoke_focus_button();
    advance(0);
    assert!(ui.get_button_line());
    pointer(&ui, 20., 20., true);
    assert!(!ui.get_button_line());
    pointer(&ui, 20., 20., false);

    observe_tab(&ui);
    ui.invoke_focus_field();
    advance(0);
    assert_no_field_outline(&ui);

    ui.invoke_focus_button();
    click(&ui, 20., 80.); // A press on the field padding, just outside the text box.
    assert_no_field_outline(&ui);
    ui.invoke_focus_button();
    click(&ui, 30., 80.); // A press inside the actual editable node.
    assert_no_field_outline(&ui);
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "a".into() });
    assert_eq!(ui.get_value(), "a");

    let choices: [(
        _,
        fn(&ControlsFixture),
        fn(&ControlsFixture) -> bool,
        fn(&ControlsFixture) -> i32,
    ); 3] = [
        (
            (15., 172.),
            ControlsFixture::invoke_focus_checkbox,
            ControlsFixture::get_checkbox_line,
            ControlsFixture::get_checked_requests,
        ),
        (
            (80., 175.),
            ControlsFixture::invoke_focus_switch,
            ControlsFixture::get_switch_line,
            ControlsFixture::get_switch_requests,
        ),
        (
            (130., 175.),
            ControlsFixture::invoke_focus_pick,
            ControlsFixture::get_pick_line,
            ControlsFixture::get_pick_requests,
        ),
    ];
    for ((x, y), focus, line, requests) in choices {
        click(&ui, x, y);
        assert!(!line(&ui));
        assert_eq!(requests(&ui), 1);
        observe_tab(&ui);
        focus(&ui);
        advance(0);
        assert!(line(&ui));
        pointer(&ui, x, y, true);
        assert!(!line(&ui));
        pointer(&ui, x, y, false);
        assert_eq!(requests(&ui), 2);
    }
}

// A small button on a touch layout now paints the full 44 px (native-only enlarged phone
// controls; it used to paint 32 px and reach 6 px past its paint), so its target is its
// paint. Reach past the paint is covered by the bare check boxes in the touch rows below.
#[test]
fn touch_hits_extend_without_painting() {
    let ui = fixture();
    assert_eq!(
        (ui.get_compact_height(), ui.get_compact_hit_height()),
        (44., 44.)
    );
    click(&ui, 30., 234.);
    assert_eq!(ui.get_activations(), 0, "above the 44 px paint");
    click(&ui, 30., 235.5);
    assert_eq!(ui.get_activations(), 10, "top edge of the paint");
}

#[derive(Clone, Copy, Debug)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}
impl Rect {
    fn of(element: &ElementHandle) -> Self {
        let (at, size) = (element.absolute_position(), element.size());
        Rect {
            x: at.x,
            y: at.y,
            w: size.width,
            h: size.height,
        }
    }
    fn right(&self) -> f32 {
        self.x + self.w
    }
    fn bottom(&self) -> f32 {
        self.y + self.h
    }
    fn overlaps(&self, other: &Rect) -> bool {
        self.x < other.right() - 0.01
            && other.x < self.right() - 0.01
            && self.y < other.bottom() - 0.01
            && other.y < self.bottom() - 0.01
    }
}

fn close(actual: f32, expected: f32) -> bool {
    (actual - expected).abs() < 0.01
}

// Dense rows of TouchRowsFixture, each left to right.
const DENSE_ROWS: [[&str; 3]; 5] = [
    ["Ba", "Bb", "Bc"],
    ["S1", "S2", "Segment three"],
    ["I1", "I2", "I3"],
    ["C1", "C2", "W1"],
    ["M1", "M2", "M3"],
];

fn touch_rows(touch: bool) -> TouchRowsFixture {
    init_no_event_loop();
    let ui = TouchRowsFixture::new().unwrap();
    ui.set_touch(touch);
    ui.show().unwrap();
    advance(0);
    ui
}

/// The painted box of a named control and its hit region.
fn paint_and_hit(ui: &TouchRowsFixture, name: &str) -> (Rect, Rect) {
    let control = named(ui, name);
    let hit = control
        .query_descendants()
        .match_inherits("KitHitArea")
        .find_first()
        .unwrap_or_else(|| panic!("{name} has no hit region"));
    (Rect::of(&control), Rect::of(&hit))
}

fn painted_gap(ui: &TouchRowsFixture, first: &str, second: &str) -> f32 {
    paint_and_hit(ui, second).0.x - paint_and_hit(ui, first).0.right()
}

fn press(ui: &TouchRowsFixture, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    advance(0);
}

#[test]
fn touch_rows_reserve_full_non_overlapping_targets() {
    let ui = touch_rows(true);
    let mut regions = Vec::new();
    for row in DENSE_ROWS {
        for name in row {
            let (paint, hit) = paint_and_hit(&ui, name);
            assert!(
                hit.w >= 44. && hit.h >= 44.,
                "{name}: hit {hit:?} below 44 px"
            );
            assert!(
                close(hit.w, paint.w.max(44.)) && close(hit.h, paint.h.max(44.)),
                "{name}: hit {hit:?} grows only to the target around {paint:?}"
            );
            assert!(
                close(hit.x + (hit.w - paint.w) / 2., paint.x)
                    && close(hit.y + (hit.h - paint.h) / 2., paint.y),
                "{name}: hit {hit:?} is centred on the paint {paint:?}"
            );
            regions.push((name, hit));
        }
    }
    for (index, (name, hit)) in regions.iter().enumerate() {
        for (other, region) in &regions[index + 1..] {
            assert!(
                !hit.overlaps(region),
                "{name} {hit:?} overlaps {other} {region:?}"
            );
        }
    }

    // Painted geometry is the enlarged touch layout's (native-only, owner-approved), unchanged
    // by the reservation. The buttons keep the fixture's fixed 32 px width.
    let size = |name| {
        let paint = paint_and_hit(&ui, name).0;
        (paint.w, paint.h)
    };
    assert_eq!(size("Ba"), (32., 44.));
    assert_eq!(size("I1"), (44., 44.));
    assert_eq!(size("C1"), (22., 22.));
    assert_eq!(size("W1"), (48., 28.));
    assert_eq!(size("S1").1, 44.);

    // Gaps widen just enough: 8 -> 12 between 32 px wide buttons, 8 -> 22 between bare
    // 22 px checkboxes; 44 px icon buttons keep 6. The checkbox and the 48 px switch name
    // no neighbour extents, so each slot assumes a neighbour of its own size: 11 (the
    // checkbox's reach) + 4 (half the 8 px gap the switch keeps) = 15 px, wider than the
    // 11 px minimum, never overlapping.
    assert!(close(painted_gap(&ui, "Ba", "Bb"), 12.));
    assert!(close(painted_gap(&ui, "Bb", "Bc"), 12.));
    assert!(close(painted_gap(&ui, "I1", "I2"), 6.));
    assert!(close(painted_gap(&ui, "C1", "C2"), 22.));
    assert!(close(painted_gap(&ui, "C2", "W1"), 15.));
    for pair in [["S1", "S2"], ["S2", "Segment three"]] {
        let gap = painted_gap(&ui, pair[0], pair[1]);
        let reach = |name| (44. - paint_and_hit(&ui, name).0.w).max(0.) / 2.;
        assert!(
            close(gap, (reach(pair[0]) + reach(pair[1])).max(2.)),
            "{pair:?}: segment gap {gap}"
        );
    }

    // A press in the widened gap reaches the nearer control.
    let (ba, _) = paint_and_hit(&ui, "Ba");
    let (bb, _) = paint_and_hit(&ui, "Bb");
    press(&ui, ba.right() + 1., ba.y + ba.h / 2.);
    assert_eq!(ui.get_last(), "Ba");
    press(&ui, bb.x - 1., bb.y + bb.h / 2.);
    assert_eq!(ui.get_last(), "Bb");
    press(&ui, bb.x + bb.w / 2., bb.y + 0.5);
    assert_eq!(ui.get_last(), "Bb", "top edge of the 44 px paint");
    ui.set_last("".into());
    press(&ui, bb.x + bb.w / 2., bb.y - 0.5);
    assert_eq!(
        ui.get_last(),
        "",
        "above the paint, which is already the full target"
    );
    // Touch segments now paint at least a 44 px square, so each target is its paint and
    // the webview's 2 px between them takes no press.
    let (s2, s2_hit) = paint_and_hit(&ui, "S2");
    assert!(
        s2.w >= 44. && close(s2_hit.x, s2.x),
        "S2 {s2:?} / {s2_hit:?}"
    );
    press(&ui, s2.x + 0.5, s2.y + s2.h / 2.);
    assert_eq!(ui.get_last(), "s2");
    ui.set_last("".into());
    press(&ui, s2.x - 1., s2.y + s2.h / 2.);
    assert_eq!(ui.get_last(), "", "the 2 px segment gap");

    // A reservation smaller than the target is reported rather than hidden.
    assert!(ui.get_chip_crowded());
    assert!(!ui.get_roomy_chip_crowded());
}

#[test]
fn mixed_touch_row_reserves_from_both_reaches() {
    let ui = touch_rows(true);
    // 32 px wide (reach 6) beside 44 px (reach 0): the webview 8 px already fits both full
    // targets, so it stays 8 (half-gap padding on every side used to make it 10).
    // 44 px beside a 22 px touch checkbox (reach 11): max(8, 0 + 11) = 11.
    let gap = painted_gap(&ui, "M1", "M2");
    assert!(close(gap, 8.), "M1-M2 gap {gap}");
    let gap = painted_gap(&ui, "M2", "M3");
    assert!(close(gap, 11.), "M2-M3 gap {gap}");
    let (m1, m1_hit) = paint_and_hit(&ui, "M1");
    let (m2, m2_hit) = paint_and_hit(&ui, "M2");
    let (m3, m3_hit) = paint_and_hit(&ui, "M3");
    assert_eq!(
        (m1.w, m1.h, m2.w, m2.h, m3.w, m3.h),
        (32., 44., 44., 44., 22., 22.)
    );
    for (name, hit) in [("M1", m1_hit), ("M2", m2_hit), ("M3", m3_hit)] {
        assert!(
            hit.w >= 44. && hit.h >= 44.,
            "{name}: hit {hit:?} below 44 px"
        );
    }
    assert!(!m1_hit.overlaps(&m2_hit) && !m2_hit.overlaps(&m3_hit));
    assert!(
        close(m1_hit.right() + 2., m2_hit.x),
        "2 px between M1 and M2 targets"
    );
    assert!(
        close(m2_hit.right(), m3_hit.x),
        "M2 and M3 targets touch exactly"
    );

    // Real dispatch at the edges of each target.
    let mid = m1.y + m1.h / 2.;
    press(&ui, m1_hit.right() - 0.5, mid);
    assert_eq!(ui.get_last(), "M1", "inside M1's reach past its paint");
    ui.set_last("".into());
    press(&ui, m1_hit.right() + 1., mid);
    assert_eq!(
        ui.get_last(),
        "",
        "the 2 px left over belongs to neither target"
    );
    press(&ui, m2.x + 0.5, mid);
    assert_eq!(ui.get_last(), "M2");
    press(&ui, m2.right() - 0.5, m2.y + m2.h / 2.);
    assert_eq!(ui.get_last(), "M2");
    press(&ui, m3_hit.x + 0.5, m3.y + m3.h / 2.);
    assert_eq!(ui.get_last(), "M3", "inside M3's reach, outside its paint");
    ui.set_last("".into());
    press(&ui, m3.x + m3.w / 2., m3_hit.y + 0.5);
    assert_eq!(ui.get_last(), "M3", "top edge of M3's target");
}

#[test]
fn pointer_rows_keep_webview_gaps_and_targets() {
    let ui = touch_rows(false);
    for row in DENSE_ROWS {
        for name in row {
            let (paint, hit) = paint_and_hit(&ui, name);
            assert!(
                close(hit.x, paint.x)
                    && close(hit.y, paint.y)
                    && close(hit.w, paint.w)
                    && close(hit.h, paint.h),
                "{name}: pointer hit {hit:?} equals the paint {paint:?}"
            );
        }
    }
    for (first, second, gap) in [
        ("Ba", "Bb", 8.),
        ("Bb", "Bc", 8.),
        ("S1", "S2", 2.),
        ("S2", "Segment three", 2.),
        ("I1", "I2", 6.),
        ("I2", "I3", 6.),
        ("C1", "C2", 8.),
        ("C2", "W1", 8.),
        ("M1", "M2", 8.),
        ("M2", "M3", 8.),
    ] {
        let actual = painted_gap(&ui, first, second);
        assert!(close(actual, gap), "{first}-{second}: {actual} != {gap}");
    }
    let size = |name| {
        let paint = paint_and_hit(&ui, name).0;
        (paint.w, paint.h)
    };
    assert_eq!(size("Ba"), (32., 24.));
    assert_eq!(size("I1"), (28., 28.));
    assert_eq!(size("C1"), (14., 14.));
    assert_eq!(size("W1"), (30., 24.));
    assert_eq!(size("S1").1, 24.);
    assert!(!ui.get_chip_crowded());
    let segment = named(&ui, "S1");
    assert_eq!(segment.accessible_role(), Some(AccessibleRole::RadioButton));
    assert_eq!(segment.accessible_checked(), Some(true));
}

fn named(ui: &impl ComponentHandle, name: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, name)
        .next()
        .unwrap_or_else(|| panic!("missing accessible node {name}"))
}

#[test]
fn controls_expose_accessible_state_and_actions() {
    let ui = fixture();
    let run = named(&ui, "Run");
    assert_eq!(run.accessible_role(), Some(AccessibleRole::Button));
    assert_eq!(run.accessible_enabled(), Some(true));
    run.invoke_accessible_default_action();
    assert_eq!(ui.get_activations(), 1);
    ui.set_pending(true);
    assert_eq!(run.accessible_enabled(), Some(false));
    assert_eq!(run.accessible_description().as_deref(), Some("Working"));
    run.invoke_accessible_default_action();
    assert_eq!(ui.get_activations(), 1);

    let remember = named(&ui, "Remember");
    assert_eq!(remember.accessible_role(), Some(AccessibleRole::Checkbox));
    assert_eq!(remember.accessible_checkable(), Some(true));
    assert_eq!(remember.accessible_checked(), Some(true));
    remember.invoke_accessible_default_action();
    assert_eq!(ui.get_checked_requests(), 1);
    assert_eq!(
        remember.accessible_checked(),
        Some(true),
        "owner-controlled value"
    );
    let sync = named(&ui, "Sync");
    assert_eq!(sync.accessible_role(), Some(AccessibleRole::Switch));
    assert_eq!(sync.accessible_checked(), Some(false));
    let pick = named(&ui, "Model: Small");
    assert_eq!(pick.accessible_role(), Some(AccessibleRole::Combobox));
    assert_eq!(pick.accessible_value().as_deref(), Some("Small"));
    assert_eq!(pick.accessible_expanded(), Some(true));
    let field = named(&ui, "Message");
    ui.set_value("Draft".into());
    assert_eq!(field.accessible_role(), Some(AccessibleRole::TextInput));
    assert_eq!(field.accessible_value().as_deref(), Some("Draft"));
}

#[test]
fn empty_state_only_exposes_available_action_and_discrete_messages() {
    init_no_event_loop();
    let ui = PrimitiveFixture::new().unwrap();
    ui.show().unwrap();
    advance(0);
    assert!(ElementHandle::find_by_accessible_label(&ui, "Reload")
        .next()
        .is_none());
    assert_eq!(
        named(&ui, "There are no results.").accessible_live_region(),
        Some(AccessibleLiveness::Polite)
    );
    ui.set_action_available(true);
    named(&ui, "Reload").invoke_accessible_default_action();
    assert_eq!(ui.get_empty_actions(), 1);

    let field = ElementQuery::from_root(&ui)
        .match_descendants()
        .match_accessible_role(AccessibleRole::TextInput)
        .match_accessible_label("Endpoint")
        .find_first()
        .expect("named editable input");
    assert_eq!(field.accessible_placeholder_text().as_deref(), Some("URL"));
    ui.set_error("Enter an endpoint.".into());
    assert_eq!(
        field.accessible_description().as_deref(),
        Some("Enter an endpoint.")
    );
    let errors: Vec<_> = ElementHandle::find_by_accessible_label(&ui, "Enter an endpoint.")
        .filter(|node| node.accessible_live_region() == Some(AccessibleLiveness::Assertive))
        .collect();
    assert_eq!(errors.len(), 1, "one live region for this error");
    assert_eq!(
        errors[0].accessible_live_region(),
        Some(AccessibleLiveness::Assertive)
    );

    ui.set_announcement("Copied".into());
    assert_eq!(
        named(&ui, "Copied").accessible_live_region(),
        Some(AccessibleLiveness::Polite)
    );
    assert_eq!(
        named(&ui, "Reading results").accessible_role(),
        Some(AccessibleRole::Text)
    );
    assert_eq!(
        named(&ui, "Made with Slint").accessible_role(),
        Some(AccessibleRole::Groupbox)
    );
    let more = named(&ui, "More: Workers");
    assert_eq!(more.accessible_enabled(), Some(false));

    let footer = named(&ui, "Inspect");
    footer.mock_single_click(PointerEventButton::Left);
    assert_eq!((ui.get_card_actions(), ui.get_footer_actions()), (0, 1));
    named(&ui, "Check results").invoke_accessible_default_action();
    assert_eq!((ui.get_card_actions(), ui.get_footer_actions()), (1, 1));
}

#[test]
fn type_tokens_match_css_at_one_hundred_percent() {
    let ui = fixture();
    let typography = ui.global::<Typography>();
    assert_eq!(typography.get_text_scale(), 1.);
    assert_eq!(
        [
            typography.get_cap_size(),
            typography.get_section_size(),
            typography.get_ui_size(),
            typography.get_content_size(),
            typography.get_reading_size(),
            typography.get_page_title_size(),
            typography.get_textarea_line_height()
        ],
        [12., 13., 14., 15., 16., 21., 19.]
    );
    typography.set_text_scale(1.5);
    assert_eq!(typography.get_page_title_size(), 31.5);
    assert_eq!(ui.get_button_height(), 42.);
}
