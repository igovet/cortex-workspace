//! Motion compositions driven by what they show: the tab switch, panel dock and
//! give-way, list insert/remove/reorder through `MotionListModel`, and the
//! 280 ms board card crossing. Time comes from the testing backend's mock clock.

use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleRole, ElementHandle,
};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use workspace_slint_ui::kit::motion::MotionListModel;

slint::slint! {
    #[edition = "1.19"]
    import { Theme } from "../ui/tokens.slint";
    import { MotionKind, MotionTokens, KitListItemMotion, KitPanelDock, KitBoardCrossing }
        from "../ui/kit/motion/index.slint";
    import { KitTabStrip, KitTab } from "../ui/kit/overlays/index.slint";
    export { Theme, MotionKind, MotionTokens, KitTab }

    export struct MotionRow { key: string, title: string, entering: bool, leaving: bool, moved-from: float }

    export component MotionFixture inherits Window {
        width: 600px;
        height: 400px;

        // Tab switch.
        in-out property <string> active-tab: "one";
        in-out property <[KitTab]> tabs: [
            { id: "one", title: "One" }, { id: "two", title: "Two" }, { id: "three", title: "Three" }];
        out property <bool> tab-switching: strip.switching;
        out property <float> tab-progress: strip.switch-progress;
        out property <string> tab-outgoing: strip.outgoing-id;
        strip := KitTabStrip {
            x: 0px;
            y: 0px;
            width: 600px;
            tabs: root.tabs;
            active-id: root.active-tab;
            selected(id) => { root.active-tab = id; }
        }

        // Panel dock and give-way.
        in-out property <bool> docked: true;
        in-out property <MotionKind> dock-kind: MotionKind.panel-dock;
        in-out property <length> dock-width: 200px;
        out property <length> dock-occupied: dock.occupied;
        out property <bool> dock-mounted: dock.mounted;
        out property <bool> dock-animating: dock.animating;
        out property <length> main-x: main.x;
        out property <length> main-width: main.width;
        HorizontalLayout {
            x: 0px;
            y: 40px;
            width: 600px;
            height: 60px;
            dock := KitPanelDock {
                docked: root.docked;
                panel-width: root.dock-width;
                kind: root.dock-kind;
                Rectangle { accessible-role: text; accessible-label: "Panel body"; }
            }
            main := Rectangle { }
        }

        // List insert, remove and reorder.
        in property <[MotionRow]> rows;
        callback row-exited(string);
        VerticalLayout {
            x: 0px;
            y: 110px;
            width: 200px;
            height: 200px;
            alignment: start;
            for row in root.rows: KitListItemMotion {
                row-height: 20px;
                entering: row.entering;
                leaving: row.leaving;
                moved-from: row.moved-from;
                accessible-role: list-item;
                accessible-label: row.key;
                accessible-value: self.animating ? "moving" : "still";
                exited => { root.row-exited(row.key); }
                Text { x: 0px; y: 0px; text: row.title; }
            }
        }

        // Board card crossing.
        in-out property <string> card-key: "card-1";
        in-out property <int> card-column: 0;
        in-out property <int> card-row: 0;
        out property <bool> card-crossing: card.crossing;
        out property <bool> card-lane-change: card.lane-change;
        out property <length> card-offset-y: card.offset-y;
        out property <duration> card-duration: card.crossing-duration;
        out property <length> card-offset-x: card.offset-x;
        card := KitBoardCrossing {
            x: 300px + root.card-column * 100px;
            y: 200px + root.card-row * 50px;
            width: 80px;
            height: 40px;
            card-key: root.card-key;
        }
    }
}

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn fixture() -> MotionFixture {
    init_no_event_loop();
    let ui = MotionFixture::new().unwrap();
    let weak = ui.as_weak();
    ui.global::<MotionTokens>().on_window_hidden(move || {
        weak.upgrade()
            .is_none_or(|ui| !ui.window().is_visible() || ui.window().is_minimized())
    });
    ui.show().unwrap();
    advance(0);
    ui
}

fn assert_near(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() < 0.5,
        "{what}: {actual} is not {expected}"
    );
}

struct List {
    model: Rc<MotionListModel<MotionRow>>,
    exits: Rc<RefCell<Vec<String>>>,
}

fn list(ui: &MotionFixture, keys: &[&str]) -> List {
    let model = Rc::new(MotionListModel::new(
        |row: &MotionRow| row.key.clone(),
        |row, motion| MotionRow {
            entering: motion.entering,
            leaving: motion.leaving,
            moved_from: motion.moved_from,
            ..row.clone()
        },
    ));
    model.set_items(items(keys));
    ui.set_rows(ModelRc::from(model.clone()));
    let exits = Rc::new(RefCell::new(Vec::new()));
    let weak = Rc::downgrade(&model);
    let log = exits.clone();
    ui.on_row_exited(move |key| {
        log.borrow_mut().push(key.to_string());
        if let Some(model) = weak.upgrade() {
            model.finish_exit(&key);
        }
    });
    advance(0);
    List { model, exits }
}

fn items(keys: &[&str]) -> Vec<MotionRow> {
    keys.iter()
        .map(|key| MotionRow {
            key: SharedString::from(*key),
            title: SharedString::from(format!("Row {key}")),
            ..MotionRow::default()
        })
        .collect()
}

fn row(ui: &MotionFixture, key: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(ui, key)
        .find(|element| element.accessible_role() == Some(AccessibleRole::ListItem))
}

fn row_state(ui: &MotionFixture, key: &str) -> String {
    row(ui, key)
        .and_then(|element| element.accessible_value())
        .map(|value| value.to_string())
        .unwrap_or_else(|| "gone".into())
}

fn row_height(ui: &MotionFixture, key: &str) -> f32 {
    row(ui, key).expect(key).size().height
}

/// The row's painted title: (y, opacity) including its reorder shift and reveal.
fn title(ui: &MotionFixture, key: &str) -> (f32, f32) {
    let label = format!("Row {key}");
    let text = ElementHandle::find_by_accessible_label(ui, &label)
        .find(|element| element.accessible_role() == Some(AccessibleRole::Text))
        .expect(&label);
    (text.absolute_position().y, text.computed_opacity())
}

fn layout_y(ui: &MotionFixture, key: &str) -> f32 {
    row(ui, key).expect(key).absolute_position().y
}

#[test]
fn tab_switch_cross_fades_only_when_the_active_tab_changes() {
    let ui = fixture();
    assert!(!ui.get_tab_switching());
    assert_eq!(ui.get_tab_progress(), 1.);

    // Unchanged: the same active tab, or the same tabs in a new model.
    ui.set_active_tab("one".into());
    advance(0);
    assert!(!ui.get_tab_switching());
    let same = ["one", "two", "three"].map(|id| KitTab {
        id: id.into(),
        title: id.into(),
    });
    ui.set_tabs(ModelRc::new(VecModel::from(same.to_vec())));
    advance(0);
    assert!(!ui.get_tab_switching());

    // A new active identity starts the cross-fade from the outgoing tab.
    ui.set_active_tab("two".into());
    advance(0);
    assert!(ui.get_tab_switching());
    assert_eq!(ui.get_tab_outgoing(), "one");
    assert_eq!(ui.get_tab_progress(), 0.);
    advance(75);
    assert_near(
        ui.get_tab_progress() * 100.,
        50.,
        "half-way share of the incoming tab",
    );
    advance(75);
    assert!(!ui.get_tab_switching());
    assert_eq!(ui.get_tab_progress(), 1.);
    assert_eq!(ui.get_tab_outgoing(), "");

    // Reversing mid-way continues from the painted share instead of jumping.
    ui.set_active_tab("three".into());
    advance(0);
    advance(30);
    let incoming = ui.get_tab_progress();
    assert!(incoming > 0. && incoming < 0.5);
    ui.set_active_tab("two".into());
    advance(0);
    assert_eq!(ui.get_tab_outgoing(), "three");
    assert_near(
        ui.get_tab_progress() * 100.,
        (1. - incoming) * 100.,
        "reversed share",
    );
    advance(150);
    assert!(!ui.get_tab_switching());
}

#[test]
fn panel_dock_gives_way_over_the_panel_token_and_stays_mounted_until_closed() {
    let ui = fixture();
    assert_eq!(ui.get_dock_occupied(), 200.);
    assert_eq!(ui.get_main_x(), 200.);
    assert!(!ui.get_dock_animating());

    // Unchanged state and a user resize do not animate.
    ui.set_docked(true);
    advance(0);
    assert!(!ui.get_dock_animating());
    ui.set_dock_width(240.);
    advance(0);
    assert!(!ui.get_dock_animating());
    assert_eq!(ui.get_dock_occupied(), 240.);
    assert_eq!(ui.get_main_width(), 360.);
    ui.set_dock_width(200.);

    // Giving way: the neighbour widens as the panel's space shrinks.
    ui.set_dock_kind(MotionKind::PanelGiveWay);
    ui.set_docked(false);
    advance(0);
    assert!(ui.get_dock_animating());
    assert!(ui.get_dock_mounted());
    assert_eq!(ui.get_dock_occupied(), 200.);
    advance(90);
    assert_near(ui.get_dock_occupied(), 100., "occupied half-way");
    assert_near(ui.get_main_x(), 100., "neighbour start half-way");
    assert_near(ui.get_main_width(), 500., "neighbour width half-way");
    advance(90);
    assert!(!ui.get_dock_animating());
    assert!(!ui.get_dock_mounted());
    assert_eq!(ui.get_dock_occupied(), 0.);
    assert_eq!(ui.get_main_width(), 600.);

    ui.set_dock_kind(MotionKind::PanelDock);
    ui.set_docked(true);
    advance(0);
    assert!(ui.get_dock_mounted());
    assert!(ui.get_dock_animating());
    advance(180);
    assert!(!ui.get_dock_animating());
    assert_eq!(ui.get_dock_occupied(), 200.);
}

#[test]
fn list_rows_enter_leave_and_reorder_by_identity() {
    let ui = fixture();
    let list = list(&ui, &["a", "b", "c"]);
    for (key, y) in [("a", 110.), ("b", 130.), ("c", 150.)] {
        assert_eq!(row_state(&ui, key), "still", "{key} at first content");
        assert_eq!(row_height(&ui, key), 20.);
        assert_eq!(layout_y(&ui, key), y);
    }

    // A refresh with the same identities in the same order animates nothing.
    list.model.set_items(items(&["a", "b", "c"]));
    advance(0);
    advance(50);
    for key in ["a", "b", "c"] {
        assert_eq!(
            row_state(&ui, key),
            "still",
            "{key} after an unchanged refresh"
        );
    }

    // Insert: the new row reveals and its neighbours give way.
    list.model.set_items(items(&["a", "x", "b", "c"]));
    advance(0);
    assert_eq!(row_state(&ui, "x"), "moving");
    assert_eq!(row_height(&ui, "x"), 0.);
    assert_eq!(row_state(&ui, "b"), "still");
    advance(75);
    assert_near(row_height(&ui, "x"), 10., "inserted row half-way");
    assert_near(layout_y(&ui, "b"), 140., "row below the insert half-way");
    advance(75);
    assert_eq!(row_state(&ui, "x"), "still");
    assert_eq!(row_height(&ui, "x"), 20.);
    assert_eq!(title(&ui, "x").1, 1.);

    // Remove: the row stays mounted until its exit completes, then unmounts.
    list.model.set_items(items(&["a", "x", "c"]));
    advance(0);
    assert_eq!(row_state(&ui, "b"), "moving");
    advance(75);
    assert_near(row_height(&ui, "b"), 10., "leaving row half-way");
    let (_, opacity) = title(&ui, "b");
    assert!(opacity > 0. && opacity < 1., "leaving row fades: {opacity}");
    assert!(list.exits.borrow().is_empty());
    advance(74);
    assert!(row(&ui, "b").is_some(), "mounted until the exit completes");
    advance(1);
    advance(0);
    assert_eq!(*list.exits.borrow(), ["b"]);
    assert!(row(&ui, "b").is_none(), "unmounted after its exit");
    assert_eq!(list.model.keys(), ["a", "x", "c"]);
    assert_eq!(layout_y(&ui, "c"), 150.);

    // Reorder: c moves from the third row to the first and travels back up.
    list.model.set_items(items(&["c", "a", "x"]));
    advance(0);
    assert_eq!(layout_y(&ui, "c"), 110.);
    assert_eq!(row_state(&ui, "c"), "moving");
    assert_eq!(title(&ui, "c").0, 150.);
    assert_eq!(row_state(&ui, "a"), "still");
    advance(90);
    assert_near(title(&ui, "c").0, 130., "moved row half-way");
    advance(90);
    assert_eq!(row_state(&ui, "c"), "still");
    assert_eq!(title(&ui, "c").0, 110.);
}

#[test]
fn hidden_window_pauses_crossing_and_keeps_a_leaving_row_mounted() {
    let ui = fixture();
    let list = list(&ui, &["a", "b"]);

    ui.set_card_column(1);
    list.model.set_items(items(&["a"]));
    advance(0);
    assert!(ui.get_card_crossing());
    advance(140);
    let offset = ui.get_card_offset_x();
    assert_near(offset, -50., "board crossing half-way");
    let height = row_height(&ui, "b");
    assert!(height > 0. && height < 20.);

    ui.hide().unwrap();
    advance(1_000);
    assert_eq!(ui.get_card_offset_x(), offset);
    assert!(ui.get_card_crossing());
    assert!(list.exits.borrow().is_empty());
    assert!(
        row(&ui, "b").is_some(),
        "a leaving row stays mounted while hidden"
    );
    assert_eq!(row_height(&ui, "b"), height);

    ui.show().unwrap();
    advance(100); // The first visible tick does not catch up on hidden time.
    assert_eq!(ui.get_card_offset_x(), offset);
    advance(140);
    assert!(!ui.get_card_crossing());
    assert_eq!(ui.get_card_offset_x(), 0.);
    advance(0);
    assert_eq!(*list.exits.borrow(), ["b"]);
    assert!(row(&ui, "b").is_none());
}

#[test]
fn board_card_crosses_in_280_ms_only_when_its_slot_changes() {
    let ui = fixture();
    assert_eq!(ui.get_card_duration(), 280);
    assert!(!ui.get_card_crossing());

    ui.set_card_column(0);
    advance(0);
    assert!(!ui.get_card_crossing());

    // Another card taking this element lands at once.
    ui.set_card_key("card-2".into());
    ui.set_card_column(2);
    advance(0);
    assert!(!ui.get_card_crossing());
    assert_eq!(ui.get_card_offset_x(), 0.);

    // The same card moving one column left crosses back from x 500 to 400.
    ui.set_card_column(1);
    advance(0);
    assert!(ui.get_card_crossing());
    assert_eq!(ui.get_card_offset_x(), 100.);
    advance(140);
    assert_near(ui.get_card_offset_x(), 50., "half-way");
    advance(139);
    assert!(ui.get_card_crossing());
    advance(1);
    assert!(!ui.get_card_crossing());
    assert_eq!(ui.get_card_offset_x(), 0.);

    // Redirected mid-way, it continues from where it is drawn.
    ui.set_card_column(2);
    advance(0);
    advance(140);
    assert_near(ui.get_card_offset_x(), -50., "drawn at x 450");
    ui.set_card_column(0);
    advance(0);
    assert_near(
        ui.get_card_offset_x(),
        150.,
        "starts from x 450 towards 300",
    );
    advance(280);
    assert!(!ui.get_card_crossing());
    assert_eq!(ui.get_card_offset_x(), 0.);
}

#[test]
fn only_a_column_change_is_a_lane_change_not_a_slide_within_the_column() {
    let ui = fixture();
    assert!(!ui.get_card_lane_change());

    // A neighbour making room slides down within its column: it moves, but stays in
    // its lane, so the host does not lift it over a card changing column.
    ui.set_card_row(1);
    advance(0);
    assert!(ui.get_card_crossing());
    assert!(!ui.get_card_lane_change());
    assert_eq!(ui.get_card_offset_y(), -50.);
    advance(140);
    assert!(!ui.get_card_lane_change());
    advance(140);
    assert!(!ui.get_card_crossing());

    // The same card then changes column: a lane change for the whole 280 ms.
    ui.set_card_column(1);
    advance(0);
    assert!(ui.get_card_crossing());
    assert!(ui.get_card_lane_change());
    advance(279);
    assert!(ui.get_card_lane_change());
    advance(1);
    assert!(!ui.get_card_crossing());
    assert!(!ui.get_card_lane_change());

    // A column change and a row change together stay a lane change.
    ui.set_card_column(2);
    ui.set_card_row(0);
    advance(0);
    assert!(ui.get_card_lane_change());
    advance(140);
    // Redirected mid-way to a row of its new column only: it is still drawn between
    // the columns, so it keeps travelling sideways above the neighbours.
    ui.set_card_row(2);
    advance(0);
    assert!(ui.get_card_lane_change());
    assert_near(ui.get_card_offset_x(), -50., "still drawn half-way");
    advance(280);
    assert!(!ui.get_card_lane_change());
    assert_eq!(ui.get_card_offset_x(), 0.);

    // After it settles, a repeated vertical-only move is a slide again, not a lane change.
    ui.set_card_row(1);
    advance(0);
    assert!(ui.get_card_crossing());
    assert!(!ui.get_card_lane_change());
    advance(280);

    // Another card taking the element (a reset) lands at once: no lane change.
    ui.set_card_key("card-9".into());
    ui.set_card_column(0);
    advance(0);
    assert!(!ui.get_card_crossing());
    assert!(!ui.get_card_lane_change());
    assert_eq!(ui.get_card_offset_x(), 0.);
    // The new card's own first column change is a lane change from its new slot.
    ui.set_card_column(1);
    advance(0);
    assert!(ui.get_card_lane_change());
    assert_eq!(ui.get_card_offset_x(), -100.);
    advance(280);
    assert!(!ui.get_card_lane_change());

    // Reduced motion places it at once: never a lane change.
    ui.global::<Theme>().set_reduced_motion(true);
    advance(0);
    ui.set_card_column(2);
    advance(0);
    assert!(!ui.get_card_crossing());
    assert!(!ui.get_card_lane_change());
    assert_eq!(ui.get_card_offset_x(), 0.);
    ui.global::<Theme>().set_reduced_motion(false);
}

#[test]
fn reduced_motion_replaces_travel_with_fade_or_none() {
    let ui = fixture();
    let list = list(&ui, &["a", "b", "c"]);
    ui.global::<Theme>().set_reduced_motion(true);
    advance(0);

    // Board crossing and panel dock: no travel and no fade.
    assert_eq!(ui.get_card_duration(), 0);
    ui.set_card_column(2);
    advance(0);
    assert!(!ui.get_card_crossing());
    assert_eq!(ui.get_card_offset_x(), 0.);
    ui.set_docked(false);
    advance(0);
    assert!(!ui.get_dock_animating());
    assert!(!ui.get_dock_mounted());
    assert_eq!(ui.get_dock_occupied(), 0.);

    // Insert: full height at once, content fades in over the quick token.
    list.model.set_items(items(&["a", "x", "b", "c"]));
    advance(0);
    assert_eq!(row_state(&ui, "x"), "moving");
    assert_eq!(row_height(&ui, "x"), 20.);
    assert_eq!(layout_y(&ui, "b"), 150.);
    assert_eq!(title(&ui, "x").1, 0.);
    advance(60);
    assert_near(title(&ui, "x").1 * 100., 50., "insert fade half-way");
    advance(60);
    assert_eq!(row_state(&ui, "x"), "still");

    // Reorder: the moved row is drawn at its new place at once.
    list.model.set_items(items(&["c", "a", "x", "b"]));
    advance(0);
    assert_eq!(row_state(&ui, "c"), "still");
    assert_eq!(title(&ui, "c").0, layout_y(&ui, "c"));

    // Remove: the row keeps its height and fades, then unmounts.
    list.model.set_items(items(&["c", "a", "x"]));
    advance(0);
    assert_eq!(row_state(&ui, "b"), "moving");
    assert_eq!(row_height(&ui, "b"), 20.);
    advance(120);
    advance(0);
    assert_eq!(*list.exits.borrow(), ["b"]);
    assert!(row(&ui, "b").is_none());

    // Tab switch stays a cross-fade, on the quick token.
    ui.set_active_tab("two".into());
    advance(0);
    assert!(ui.get_tab_switching());
    advance(119);
    assert!(ui.get_tab_switching());
    advance(1);
    assert!(!ui.get_tab_switching());
}
