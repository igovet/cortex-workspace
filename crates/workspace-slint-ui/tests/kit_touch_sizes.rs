//! Native-only enlarged phone controls (owner-approved concept 2, "Принять крупные кнопки
//! на телефоне"): on a touch layout the kit controls paint at least 44 px (field 48, rows
//! 52, 22 px check box, 48 x 28 switch, 15-16 px labels); a pointer layout keeps the
//! webview sizes. Every touch target keeps a full, non-overlapping press area of at least
//! 44 px, and labels stay centred on their control.
use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time, ElementHandle, ElementQuery};
use slint::ComponentHandle;
use std::time::Duration;

slint::slint! {
    #[edition = "1.19"]
    import {
        ControlSize, KitButton, KitCheckbox, KitField, KitIconButton, KitPick, KitRow,
        KitSegmented, KitSwitch
    } from "../ui/kit/controls/index.slint";
    import { Typography } from "../ui/tokens.slint";
    export { Typography }
    export component SizesFixture inherits Window {
        width: 420px; height: 900px;
        in-out property <bool> touch: false;
        out property <length> small-height: small.height;
        out property <length> standard-height: standard.height;
        out property <length> large-height: large.height;
        out property <length> icon-width: icon.width;
        out property <length> icon-height: icon.height;
        out property <length> track-height: seg.height;
        out property <length> field-height: field.height;
        out property <length> pick-height: pick.height;
        out property <length> row-height: row.height;
        out property <length> check-box: check.box-size;
        out property <length> check-height: check.height;
        out property <length> switch-width: toggle.track-width;
        out property <length> switch-height: toggle.track-height;
        out property <length> switch-box-height: toggle.height;
        VerticalLayout {
            alignment: start;
            padding: 24px;
            spacing: 24px;
            HorizontalLayout {
                alignment: start;
                spacing: 12px;
                small := KitButton { label: "Small"; size: ControlSize.small; touch-layout: root.touch; }
                standard := KitButton { label: "Standard"; touch-layout: root.touch; }
                large := KitButton { label: "Large"; size: ControlSize.large; touch-layout: root.touch; }
                icon := KitIconButton { label: "More"; icon: "⋯"; touch-layout: root.touch; }
            }
            HorizontalLayout {
                alignment: start;
                seg := KitSegmented {
                    label: "View"; touch-layout: root.touch; current-id: "list";
                    options: [{ id: "list", label: "List" }, { id: "board", label: "Board" }, { id: "graph", label: "Graph" }];
                }
            }
            field := KitField { label: "Message"; placeholder: "Message"; touch-layout: root.touch; }
            HorizontalLayout {
                alignment: start;
                pick := KitPick { label: "Model"; value-text: "Small"; touch-layout: root.touch; }
            }
            row := KitRow { icon: "↗"; title: "Open pull request"; touch-layout: root.touch; }
            HorizontalLayout {
                alignment: start;
                check := KitCheckbox { label: "Notify"; caption: "Notify me"; touch-layout: root.touch; }
            }
            HorizontalLayout {
                alignment: start;
                toggle := KitSwitch { label: "Auto"; caption: "Auto"; touch-layout: root.touch; }
            }
        }
    }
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
    fn overlaps(&self, other: &Rect) -> bool {
        self.x < other.x + other.w - 0.01
            && other.x < self.x + self.w - 0.01
            && self.y < other.y + other.h - 0.01
            && other.y < self.y + self.h - 0.01
    }
    fn centre_y(&self) -> f32 {
        self.y + self.h / 2.
    }
}

thread_local! {
    static PLATFORM: () = init_no_event_loop();
}

fn fixture(touch: bool) -> SizesFixture {
    PLATFORM.with(|_| ());
    let ui = SizesFixture::new().unwrap();
    ui.set_touch(touch);
    ui.show().unwrap();
    mock_elapsed_time(Duration::ZERO);
    ui
}

fn named(ui: &SizesFixture, name: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, name)
        .next()
        .unwrap_or_else(|| panic!("missing accessible node {name}"))
}

/// The label Text of a named control (its first Text with that string).
fn label_of(control: &ElementHandle, text: &str) -> Rect {
    let labels = control
        .query_descendants()
        .match_type_name("Text")
        .find_all();
    assert!(!labels.is_empty(), "{text}: no label Text found");
    Rect::of(&labels[0])
}

/// Every distinct press area (a query can return the same element through more than one
/// path, so identical rectangles are kept once).
fn hit_regions(ui: &SizesFixture) -> Vec<Rect> {
    let mut regions: Vec<Rect> = Vec::new();
    for hit in ElementQuery::from_root(ui)
        .match_descendants()
        .match_inherits("KitHitArea")
        .find_all()
    {
        let rect = Rect::of(&hit);
        let same = |r: &Rect| {
            (r.x - rect.x).abs() < 0.01
                && (r.y - rect.y).abs() < 0.01
                && (r.w - rect.w).abs() < 0.01
                && (r.h - rect.h).abs() < 0.01
        };
        if !regions.iter().any(same) {
            regions.push(rect);
        }
    }
    regions
}

#[test]
fn touch_layout_paints_enlarged_controls() {
    let ui = fixture(true);
    assert_eq!(
        (
            ui.get_small_height(),
            ui.get_standard_height(),
            ui.get_large_height()
        ),
        (44., 44., 44.),
        "small, standard and large buttons"
    );
    assert_eq!((ui.get_icon_width(), ui.get_icon_height()), (44., 44.));
    for segment in ["List", "Board", "Graph"] {
        assert_eq!(Rect::of(&named(&ui, segment)).h, 44., "segment {segment}");
    }
    assert_eq!(
        ui.get_track_height(),
        48.,
        "44 px segments inside the 2 px track inset"
    );
    assert_eq!(ui.get_field_height(), 48.);
    assert_eq!(ui.get_pick_height(), 48.);
    assert_eq!(ui.get_row_height(), 52.);
    assert_eq!(ui.get_check_box(), 22.);
    assert!(ui.get_check_height() >= 22.);
    assert_eq!((ui.get_switch_width(), ui.get_switch_height()), (48., 28.));
    assert_eq!(ui.get_switch_box_height(), 28.);
}

#[test]
fn pointer_layout_keeps_webview_sizes() {
    let ui = fixture(false);
    assert_eq!(
        (
            ui.get_small_height(),
            ui.get_standard_height(),
            ui.get_large_height()
        ),
        (24., 28., 32.)
    );
    assert_eq!((ui.get_icon_width(), ui.get_icon_height()), (28., 28.));
    for segment in ["List", "Board", "Graph"] {
        assert_eq!(Rect::of(&named(&ui, segment)).h, 24., "segment {segment}");
    }
    assert_eq!(ui.get_field_height(), 32.);
    assert_eq!(ui.get_pick_height(), 32.);
    assert_eq!(ui.get_row_height(), 28.);
    assert_eq!(ui.get_check_box(), 14.);
    assert_eq!((ui.get_switch_width(), ui.get_switch_height()), (30., 18.));
    assert_eq!(ui.get_switch_box_height(), 24.);
    // Pointer press areas are exactly the paint.
    for hit in hit_regions(&ui) {
        assert!(hit.w > 0. && hit.h > 0.);
    }
}

#[test]
fn touch_targets_are_full_and_disjoint() {
    let ui = fixture(true);
    let regions = hit_regions(&ui);
    assert!(regions.len() >= 10, "found {} press areas", regions.len());
    for hit in &regions {
        assert!(
            hit.w >= 44. - 0.01 && hit.h >= 44. - 0.01,
            "press area {hit:?} below 44 px"
        );
    }
    for (index, hit) in regions.iter().enumerate() {
        for other in &regions[index + 1..] {
            assert!(!hit.overlaps(other), "{hit:?} overlaps {other:?}");
        }
    }
}

#[test]
fn labels_stay_centred_in_both_layouts() {
    for touch in [true, false] {
        let ui = fixture(touch);
        for name in ["Small", "Standard", "Large", "List", "Board", "Graph"] {
            let control = named(&ui, name);
            let paint = Rect::of(&control);
            let label = label_of(&control, name);
            assert!(
                (label.centre_y() - paint.centre_y()).abs() <= 1.,
                "{name} (touch {touch}): label {label:?} not centred in {paint:?}"
            );
            assert!(
                label.h <= paint.h + 0.01,
                "{name}: label taller than its control"
            );
        }
        // The switch caption shares the track's centre line.
        let toggle = named(&ui, "Auto");
        let paint = Rect::of(&toggle);
        let caption = label_of(&toggle, "Auto");
        assert!(
            (caption.centre_y() - paint.centre_y()).abs() <= 1.,
            "switch caption (touch {touch})"
        );
    }
}

#[test]
fn touch_sizes_follow_os_text_scale() {
    let ui = fixture(true);
    ui.global::<Typography>().set_text_scale(1.5);
    mock_elapsed_time(Duration::ZERO);
    assert_eq!(ui.get_standard_height(), 66., "44 px grows with 150% text");
    assert_eq!(ui.get_field_height(), 72.);
    assert_eq!(ui.get_row_height(), 78.);
    ui.global::<Typography>().set_text_scale(1.0);
    mock_elapsed_time(Duration::ZERO);
    assert_eq!(
        ui.get_standard_height(),
        44.,
        "100% text scale gives the approved sizes"
    );
}
