//! Native kit tests through Slint's real input dispatch.
use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleLiveness, AccessibleRole, ElementHandle,
};
use i_slint_core::window::{PopupWindowLocation, WindowInner};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, SharedString};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use workspace_slint_ui::kit::overlays::{copy::copy_id, find_menu_item};

slint::slint! {
    #[edition = "1.19"]
    import { Theme } from "../ui/tokens.slint";
    import { KitButton, KitField } from "../ui/kit/controls/index.slint";
    import { InputScope, InputModality, MotionKind, MotionTokens, KitCopyState, KitMenu, KitMenuEntry,
             KitTabStrip, KitPanelGrip, KitTooltip, KitScroller, KitCopyId, KitDialog, KitSheet,
             KitContentTransition, KitWindow, KitViewport } from "../ui/kit/overlays/index.slint";
    export { Theme, MotionKind, MotionTokens, KitCopyState, InputModality, KitViewport }

    // A short window through the kit's window-level integration (KitWindow): the copy
    // popover's natural content is taller than the window allows.
    export component ShortCopyFixture inherits KitWindow {
        in-out property <length> window-height: 100px;
        width: 300px;
        height: window-height;
        out property <KitCopyState> state: copy.state;
        out property <bool> open: copy.manual-open;
        out property <bool> known: copy.viewport-known;
        out property <bool> scrolls: copy.panel-scrolls;
        out property <bool> field-focused: copy.manual-focused;
        out property <bool> close-focused: copy.close-focused;
        out property <bool> button-focused: copy.button-focused;
        out property <length> panel-x: copy.panel-x;
        out property <length> panel-y: copy.panel-y;
        out property <length> panel-width: copy.panel-width;
        out property <length> panel-height: copy.panel-height;
        callback focus-copy();
        focus-copy => { copy.focus-control(); }
        copy := KitCopyId {
            x: 10px; y: 30px;
            object-id: "short-724e";
            label: "Copy short ID";
            manual-message: "Copy the short ID";
            write-clipboard(id) => { return false; }
        }
    }

    export component OverlayFixture inherits Window {
        width: 520px;
        height: 440px;
        in-out property <bool> live-dialog;
        in-out property <bool> live-sheet;
        in-out property <bool> hover-tip;
        in-out property <bool> focus-tip;
        in-out property <bool> touch;
        in-out property <length> pointer-x: 20px;
        in-out property <length> pointer-y: 30px;
        out property <bool> tip-shown: tooltip.shown;
        out property <length> tip-x: tooltip.tip-x;
        out property <length> tip-y: tooltip.tip-y;
        out property <length> tip-width: tooltip.tip-width;
        out property <length> tip-height: tooltip.tip-height;
        out property <length> tab-height: tabstrip.height;
        in-out property <string> active-tab: "one";
        out property <string> focused-tab: tabstrip.focused-id;
        in-out property <string> closed-tab;
        out property <string> moved-tab;
        out property <int> move-index: -1;
        out property <int> new-tabs;
        in-out property <bool> tab-touch: true;
        out property <length> touch-tab-height: touchtabs.height;
        in-out property <string> touch-active: "alpha";
        in-out property <string> touch-closed;
        out property <int> touch-new;
        in-out property <bool> right;
        in-out property <length> panel-width: 240px;
        out property <length> panel-preview: grip.preview-width;
        out property <bool> dragging: grip.dragging;
        out property <bool> grip-focused: grip.has-focus;
        out property <bool> grip-line: grip.focus-shown;
        in-out property <length> scroll-content: 30px;
        in-out property <bool> auto-gutter;
        out property <length> content-width: scroller.content-width;
        out property <length> track-width: scroller.track-width;
        out property <length> scroll-offset: scroller.offset;
        out property <bool> can-scroll: scroller.can-scroll;
        in-out property <bool> narrow-scroll;
        in-out property <string> copy-value: "task-724e";
        out property <KitCopyState> copy-state: copy.state;
        out property <bool> copy-focused: copy.button-focused;
        out property <bool> manual-focused: copy.manual-focused;
        out property <string> clipboard-sink: sink.text;
        out property <bool> manual-open: copy.manual-open;
        out property <length> manual-x: copy.panel-x;
        out property <length> manual-y: copy.panel-y;
        out property <length> manual-width: copy.panel-width;
        out property <length> manual-height: copy.panel-height;
        out property <bool> manual-above: copy.panel-above;
        in-out property <length> edge-x: 400px;
        in-out property <length> edge-y: 300px;
        out property <KitCopyState> edge-state: edge.state;
        out property <bool> edge-open: edge.manual-open;
        out property <bool> edge-button-focused: edge.button-focused;
        out property <bool> edge-manual-focused: edge.manual-focused;
        out property <length> edge-panel-x: edge.panel-x;
        out property <length> edge-panel-y: edge.panel-y;
        out property <length> edge-panel-width: edge.panel-width;
        out property <length> edge-panel-height: edge.panel-height;
        out property <bool> edge-panel-above: edge.panel-above;
        out property <bool> clipped-open: clipped.manual-open;
        out property <bool> clipped-manual-focused: clipped.manual-focused;
        out property <length> clipped-panel-x: clipped.panel-x;
        out property <length> clipped-panel-y: clipped.panel-y;
        out property <length> clipped-panel-width: clipped.panel-width;
        out property <length> clipped-panel-height: clipped.panel-height;
        callback focus-edge();
        callback focus-clipped();
        callback write-id(string) -> bool;
        callback focus-tabs();
        callback focus-grip();
        callback focus-copy();
        callback focus-sink();
        out property <bool> dialog-presented: dialog.presented;
        out property <bool> dialog-animating: dialog.animating;
        out property <bool> sheet-presented: sheet.presented;
        out property <int> modal-activations;
        out property <int> sheet-activations;
        out property <int> background-activations;
        in-out property <int> revision;
        in-out property <float> endpoint;
        in-out property <MotionKind> motion-kind: MotionKind.board-crossing;
        out property <bool> moving: transition.running;
        out property <float> travel: transition.travel-value;
        out property <float> old-alpha: transition.outgoing-opacity;
        out property <float> new-alpha: transition.incoming-opacity;
        out property <duration> motion-duration: transition.duration;

        focus-tabs => { tabstrip.focus-active(); }
        focus-grip => { grip.focus-control(); }
        focus-copy => { copy.focus-control(); }
        focus-sink => { sink.focus-control(); }
        focus-edge => { edge.focus-control(); }
        focus-clipped => { clipped.focus-control(); }
        in-out property <bool> menu-open;
        in-out property <[KitMenuEntry]> entries: [
            { id: "archive", label: "Archive" },
            { id: "hidden", label: "Hidden", hidden: true },
            { id: "inert", label: "Inert", inert: true },
            { id: "approve", label: "Approve" },
            { id: "export", label: "Export", disabled-reason: "Not available" },
            { id: "pin", label: "Pin" }
        ];
        out property <int> current-index: menu.current-index;
        out property <bool> menu-presented: menu.presented;
        out property <string> prefix: menu.search-prefix;
        out property <bool> opener-focused: opener.has-focus;
        out property <bool> opener-line: opener.focus-shown;
        out property <string> selected-id;
        callback find-entry([KitMenuEntry], int, int, string) -> int;

        forward-focus: input;
        input := InputScope {
            capture-key-pressed(event) => {
                InputModality.observe-key(event.text);
                if (event.text == Key.Escape && !root.menu-open) { return tooltip.handle-escape(); }
                return reject;
            }
            opener := KitButton {
                x: 10px; y: 10px; width: 120px;
                label: "Actions";
                accessible-description: tooltip.description;
                activated => { root.background-activations += 1; root.menu-open = true; }
            }
            tabstrip := KitTabStrip {
                x: 10px; y: 80px; width: 300px;
                tabs: [{ id: "one", title: "First" }, { id: "two", title: "Second" }, { id: "three", title: "Third" }];
                active-id: root.active-tab;
                selected(id) => { root.active-tab = id; }
                close-requested(id) => { root.closed-tab = id; }
                new-requested => { root.new-tabs += 1; }
                move-requested(id, index) => {
                    root.moved-tab = id;
                    root.move-index = index;
                }
            }
            // A phone strip: touch layout unless tab-touch is cleared.
            touchtabs := KitTabStrip {
                x: 10px; y: 380px; width: 500px;
                touch-layout: root.tab-touch;
                label: "Touch tabs";
                new-label: "New touch tab";
                tabs: [{ id: "alpha", title: "Alpha" }, { id: "beta", title: "Beta" }, { id: "gamma", title: "Gamma" }];
                active-id: root.touch-active;
                selected(id) => { root.touch-active = id; }
                close-requested(id) => { root.touch-closed = id; }
                new-requested => { root.touch-new += 1; }
            }
            grip := KitPanelGrip {
                x: 260px; y: 150px; height: 80px;
                label: "Panel width";
                left-panel: !root.right;
                panel-width: root.panel-width;
                minimum: 200px; maximum: 340px; initial-width: 240px;
                resize-requested(value) => { root.panel-width = value; }
            }
            copy := KitCopyId {
                x: 10px; y: 250px; width: 240px;
                object-id: root.copy-value;
                label: "Copy task ID";
                viewport-width: root.width;
                viewport-height: root.height;
                write-clipboard(id) => { return root.write-id(id); }
            }
            edge := KitCopyId {
                x: root.edge-x; y: root.edge-y;
                object-id: "edge-724e";
                label: "Copy edge ID";
                manual-message: "Copy the edge ID";
                viewport-width: root.width;
                viewport-height: root.height;
                write-clipboard(id) => { return false; }
            }
            // A small clipping container: the popover must not be cut by it.
            Rectangle {
                x: 300px; y: 200px; width: 60px; height: 34px;
                clip: true;
                clipped := KitCopyId {
                    x: 0px; y: 0px;
                    object-id: "clipped-724e";
                    label: "Copy clipped ID";
                    manual-message: "Copy the clipped ID";
                    viewport-width: root.width;
                    viewport-height: root.height;
                    write-clipboard(id) => { return false; }
                }
            }
            sink := KitField { x: 270px; y: 250px; width: 200px; label: "Clipboard test sink"; }
            scroller := KitScroller {
                x: 290px; y: 140px; width: 180px; height: 90px;
                narrow: root.narrow-scroll;
                auto-gutter: root.auto-gutter;
                touch-layout: root.touch;
                Rectangle {
                    height: root.scroll-content;
                    accessible-role: groupbox;
                    accessible-label: "Scrolled content";
                }
            }
            transition := KitContentTransition {
                kind: root.motion-kind;
                target: root.endpoint;
                revision: root.revision;
            }
            tooltip := KitTooltip {
                message: "Show details";
                hovered: root.hover-tip;
                trigger-focused: root.focus-tip;
                touch-layout: root.touch;
                pointer-x: root.pointer-x;
                pointer-y: root.pointer-y;
                anchor-x: 14px;
                anchor-top: 40px;
                anchor-bottom: 68px;
            }
            menu := KitMenu {
                open <=> root.menu-open;
                entries: root.entries;
                find-entry(entries, at, step, prefix) => { return root.find-entry(entries, at, step, prefix); }
                label: "Action menu";
                touch-layout: root.touch;
                anchor-x: opener.x;
                anchor-top: opener.y;
                anchor-bottom: opener.y + opener.height;
                restore-focus => { opener.focus-control(); }
                activated(id) => { root.selected-id = id; }
            }
            dialog := KitDialog {
                open <=> root.live-dialog;
                title: "Confirm change";
                preferred-panel-width: 320px;
                preferred-panel-height: 180px;
                KitButton { label: "Confirm"; activated => { root.modal-activations += 1; } }
            }
            sheet := KitSheet {
                open <=> root.live-sheet;
                title: "Sheet actions";
                preferred-panel-height: 130px;
                safe-bottom: 20px;
                KitButton { label: "Sheet child"; activated => { root.sheet-activations += 1; } }
            }
        }
    }
}

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn fixture() -> OverlayFixture {
    init_no_event_loop();
    let fixture = OverlayFixture::new().unwrap();
    fixture.on_find_entry(|entries, start, step, prefix| {
        find_menu_item(entries.row_count(), start, step, &prefix, |i| {
            let item = entries.row_data(i)?;
            (!item.hidden && !item.inert).then_some(item.label)
        })
    });
    fixture.show().unwrap();
    advance(0);
    fixture
}

fn key(ui: &OverlayFixture, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    advance(0);
}

#[test]
fn menu_skips_hidden_and_inert_entries_and_wraps() {
    let ui = fixture();
    key(&ui, Key::Tab);
    assert!(ui.get_opener_focused());
    key(&ui, Key::Return);
    assert!(ui.get_menu_open());
    assert_eq!(ui.get_current_index(), 0);

    key(&ui, Key::DownArrow);
    assert_eq!(ui.get_current_index(), 3);
    key(&ui, Key::End);
    assert_eq!(ui.get_current_index(), 5);
    key(&ui, Key::DownArrow);
    assert_eq!(ui.get_current_index(), 0);
    key(&ui, Key::UpArrow);
    assert_eq!(ui.get_current_index(), 5);
    key(&ui, Key::Home);
    assert_eq!(ui.get_current_index(), 0);

    key(&ui, "a");
    assert_eq!(ui.get_current_index(), 3);
    key(&ui, "p");
    assert_eq!(ui.get_prefix(), "ap");
    assert_eq!(ui.get_current_index(), 3);
    advance(599);
    assert_eq!(ui.get_prefix(), "ap");
    advance(1);
    assert_eq!(ui.get_prefix(), "");

    key(&ui, "e");
    assert_eq!(ui.get_current_index(), 4);
    key(&ui, " ");
    assert!(ui.get_menu_open());
    assert_eq!(ui.get_selected_id(), "");
    key(&ui, Key::Escape);
    assert!(!ui.get_menu_open());
    assert!(ui.get_opener_focused());
    assert!(ui.get_opener_line());

    key(&ui, Key::Return);
    key(&ui, Key::End);
    key(&ui, " ");
    assert_eq!(ui.get_selected_id(), "pin");
    assert!(!ui.get_menu_open());
}

fn named(ui: &OverlayFixture, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .unwrap_or_else(|| panic!("no accessible element named {label}"))
}

fn pointer(ui: &OverlayFixture, x: f32, y: f32, pressed: bool) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(if pressed {
        WindowEvent::PointerPressed { position, button }
    } else {
        WindowEvent::PointerReleased { position, button }
    });
    advance(0);
}

#[test]
fn menu_empty_model_keeps_escape() {
    let ui = fixture();
    key(&ui, Key::Tab);
    key(&ui, Key::Return);
    assert_eq!(ui.get_current_index(), 0);
    // The currently focused row vanishes while the menu stays open.
    ui.set_entries(slint::ModelRc::default());
    advance(0);
    assert_eq!(ui.get_current_index(), -1);
    key(&ui, Key::DownArrow);
    assert_eq!(ui.get_current_index(), -1);
    key(&ui, Key::Escape);
    assert!(ui.get_opener_focused());
}

#[test]
fn menu_touch_target_extends_beyond_its_paint() {
    let ui = fixture();
    ui.set_touch(true);
    pointer(&ui, 20., 20., true);
    pointer(&ui, 20., 20., false);
    assert!(ui.get_menu_open());
    assert!(!ui.get_opener_line());
    let row = named(&ui, "Archive");
    assert!(row.size().height >= 44.);
    let disabled = named(&ui, "Export");
    assert_eq!(
        disabled.accessible_description().as_deref(),
        Some("Not available")
    );
    assert_eq!(disabled.accessible_enabled(), Some(false));
    assert_eq!(named(&ui, "Action menu").accessible_expanded(), Some(true));
    assert!(ElementHandle::find_by_accessible_label(&ui, "Inert")
        .next()
        .is_none());
    // Menu at y=42 with 4px inset and 4px touch padding. y=52 is
    // above the painted 30px row and still belongs to Archive's hit slot.
    pointer(&ui, 30., 52., true);
    pointer(&ui, 30., 52., false);
    assert_eq!(ui.get_selected_id(), "archive");
    assert!(!ui.get_menu_open());
    assert!(!ui.get_opener_line());
}

#[test]
fn tab_selection_roves_and_only_the_active_close_is_a_tab_stop() {
    let ui = fixture();
    let first = named(&ui, "First");
    let third = named(&ui, "Third");
    assert_eq!(first.accessible_role(), Some(AccessibleRole::Tab));
    assert_eq!(first.accessible_item_selected(), Some(true));
    assert_eq!(third.accessible_item_selected(), Some(false));
    assert_eq!(ui.get_tab_height(), 38.);

    key(&ui, Key::Tab); // opener
    key(&ui, Key::Tab); // first tab, not an inactive close
    assert_eq!(ui.get_focused_tab(), "one");
    key(&ui, Key::LeftArrow);
    assert_eq!(ui.get_active_tab(), "three");
    assert_eq!(ui.get_focused_tab(), "three");
    assert_eq!(third.accessible_item_selected(), Some(true));
    key(&ui, Key::RightArrow);
    assert_eq!(ui.get_active_tab(), "one");
    assert_eq!(ui.get_focused_tab(), "one");
    key(&ui, Key::RightArrow);
    assert_eq!(ui.get_active_tab(), "two");
    assert_eq!(ui.get_focused_tab(), "two");
    key(&ui, Key::Tab);
    key(&ui, Key::Return);
    assert_eq!(ui.get_closed_tab(), "two");
}

#[test]
fn tab_drag_moves_by_id_without_selecting_or_accepting_outside_drops() {
    let ui = fixture();
    ui.set_active_tab("three".into());
    pointer(&ui, 30., 102., true);
    pointer(&ui, 210., 102., false);
    assert_eq!(ui.get_moved_tab(), "one");
    assert_eq!(ui.get_move_index(), 2);
    assert_eq!(ui.get_active_tab(), "three");
    pointer(&ui, 120., 102., true);
    pointer(&ui, 470., 110., false);
    advance(1);
    assert_eq!(
        ui.get_moved_tab(),
        "one",
        "outside release does not move a tab"
    );

    pointer(&ui, 120., 102., true);
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(210., 102.),
    });
    key(&ui, Key::Escape);
    pointer(&ui, 210., 102., false);
    assert_eq!(ui.get_moved_tab(), "one", "Escape cancels the reorder");
    pointer(&ui, 120., 102., true);
    pointer(&ui, 120., 102., false);
    assert_eq!(ui.get_active_tab(), "two", "ordinary click still selects");
}

#[test]
fn grip_keyboard_pointer_commit_and_escape() {
    let ui = fixture();
    ui.invoke_focus_grip();
    key(&ui, Key::RightArrow);
    assert_eq!(ui.get_panel_width(), 256.);
    assert!(ui.get_grip_line());
    key(&ui, Key::Home);
    assert_eq!(ui.get_panel_width(), 200.);
    key(&ui, Key::LeftArrow);
    assert_eq!(ui.get_panel_width(), 200.);
    key(&ui, Key::End);
    assert_eq!(ui.get_panel_width(), 340.);
    ui.set_right(true);
    key(&ui, Key::RightArrow);
    assert_eq!(ui.get_panel_width(), 330.);
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Shift.into(),
    });
    key(&ui, Key::RightArrow);
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Shift.into(),
    });
    assert_eq!(ui.get_panel_width(), 290.);

    let semantic = named(&ui, "Panel width");
    assert_eq!(semantic.accessible_role(), Some(AccessibleRole::Slider));
    assert_eq!(semantic.accessible_value().as_deref(), Some("290"));
    assert_eq!(semantic.accessible_value_minimum(), Some(200.));
    assert_eq!(semantic.accessible_value_maximum(), Some(340.));

    pointer(&ui, 264., 174., true);
    assert!(ui.get_dragging());
    assert!(ui.get_grip_focused());
    assert!(!ui.get_grip_line());
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(286., 174.),
    });
    assert_eq!(ui.get_panel_preview(), 268.);
    assert_eq!(ui.get_panel_width(), 290.);
    key(&ui, Key::Escape);
    assert!(!ui.get_dragging());
    pointer(&ui, 286., 174., false);
    assert_eq!(ui.get_panel_width(), 290.);

    pointer(&ui, 264., 174., true);
    pointer(&ui, 286., 174., false);
    assert_eq!(ui.get_panel_width(), 268.);
}

#[test]
fn tooltip_delay_flip_keyboard_anchor_and_dismissal() {
    let ui = fixture();
    ui.set_hover_tip(true);
    advance(0);
    advance(499);
    assert!(!ui.get_tip_shown());
    advance(1);
    assert!(ui.get_tip_shown());
    assert_eq!((ui.get_tip_x(), ui.get_tip_y()), (32., 46.));
    ui.set_pointer_x(508.);
    ui.set_pointer_y(430.);
    assert!(ui.get_tip_x() + ui.get_tip_width() <= 496.);
    assert!(ui.get_tip_y() + ui.get_tip_height() <= 422.);

    ui.set_hover_tip(false);
    advance(0);
    assert!(!ui.get_tip_shown());
    ui.set_focus_tip(true);
    key(&ui, Key::Tab);
    advance(500);
    assert!(ui.get_tip_shown());
    assert_eq!((ui.get_tip_x(), ui.get_tip_y()), (14., 74.));
    assert_eq!(
        named(&ui, "Actions").accessible_description().as_deref(),
        Some("Show details")
    );
    key(&ui, Key::Escape);
    assert!(!ui.get_tip_shown());
    ui.set_focus_tip(false);
    advance(0);
    ui.set_focus_tip(true);
    advance(0);
    advance(500);
    assert!(ui.get_tip_shown());

    ui.global::<InputModality>().invoke_pointer_pressed();
    advance(0);
    assert!(!ui.get_tip_shown());
    ui.set_touch(true);
    ui.set_hover_tip(true);
    advance(600);
    assert!(!ui.get_tip_shown());
}

#[test]
fn thin_auto_gutter_only_takes_space_for_overflow() {
    let ui = fixture();
    ui.set_narrow_scroll(true);
    ui.set_auto_gutter(true);
    assert_eq!((ui.get_track_width(), ui.get_content_width()), (0., 156.));
    ui.set_scroll_content(280.);
    advance(0);
    assert_eq!((ui.get_track_width(), ui.get_content_width()), (8., 148.));
    ui.set_scroll_content(30.);
    advance(0);
    assert_eq!(ui.get_track_width(), 0.);
}

#[test]
fn reserved_scroll_gutter_preserves_content_width() {
    let ui = fixture();
    assert_eq!(ui.get_track_width(), 11.);
    assert_eq!(ui.get_content_width(), 156.);
    assert!(!ui.get_can_scroll());
    ui.set_scroll_content(280.);
    advance(0);
    assert!(ui.get_can_scroll());
    assert_eq!(ui.get_content_width(), 156.);
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(340., 170.),
        delta_x: 0.,
        delta_y: -40.,
    });
    assert!(ui.get_scroll_offset() > 0.);
    ui.set_narrow_scroll(true);
    assert_eq!(ui.get_track_width(), 8.);
    assert_eq!(ui.get_content_width(), 156.);
    ui.set_touch(true);
    assert_eq!(ui.get_track_width(), 0.);
    ui.set_scroll_content(30.);
    advance(0);
    assert_eq!(ui.get_scroll_offset(), 0.);
}

#[test]
fn short_scroll_content_starts_at_the_top_of_the_viewport() {
    let ui = fixture();
    let top = || {
        let content = ElementHandle::find_by_accessible_label(&ui, "Scrolled content")
            .next()
            .expect("the scrolled content");
        (content.absolute_position().y, content.size().height)
    };
    // The scroller is 90 px tall at y 140; 30 px of content sits at its top, not its middle.
    assert_eq!(top(), (140., 30.));
    ui.set_scroll_content(60.);
    advance(0);
    assert_eq!(top(), (140., 60.));
    // Taller content starts at the top too until it is scrolled.
    ui.set_scroll_content(280.);
    advance(0);
    assert_eq!(top(), (140., 280.));
}

fn with_control(ui: &OverlayFixture, text: &str) {
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    key(ui, text);
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
}

const MANUAL: &str = "Clipboard unavailable. Copy the selected ID.";
const WINDOW: (f32, f32) = (520., 440.);

/// The popover's panel is rendered where the placement says, fully inside the window.
fn assert_panel_rendered_at(ui: &OverlayFixture, label: &str, placed: (f32, f32, f32, f32)) {
    let (x, y, width, height) = placed;
    let panel = ElementHandle::find_by_accessible_label(ui, label)
        .find(|node| node.accessible_role() == Some(AccessibleRole::Groupbox))
        .unwrap_or_else(|| panic!("no rendered manual-copy panel {label}"));
    let size = panel.size();
    assert_eq!(
        (size.width, size.height),
        (width, height),
        "rendered size of {label}"
    );
    // ElementHandle positions inside a popup are popup-relative; the window keeps
    // the origin at which the popup is actually composited.
    let inner = WindowInner::from_pub(ui.window());
    let popups = inner.active_popups();
    assert_eq!(popups.len(), 1, "exactly one popover is open");
    match &popups[0].location {
        PopupWindowLocation::ChildWindow(at) => {
            assert_eq!((at.x, at.y), (x, y), "rendered origin of {label}")
        }
        PopupWindowLocation::TopLevel(_) => panic!("testing backend uses child popups"),
    }
    assert_inside_window(placed);
}

fn assert_inside_window((x, y, width, height): (f32, f32, f32, f32)) {
    assert!(width > 0. && height > 0.);
    assert!(x >= 8. && y >= 8., "origin {x},{y} keeps the window margin");
    assert!(
        x + width <= WINDOW.0 - 8.,
        "right edge {} inside",
        x + width
    );
    assert!(
        y + height <= WINDOW.1 - 8.,
        "bottom edge {} inside",
        y + height
    );
}

fn edge_panel(ui: &OverlayFixture) -> (f32, f32, f32, f32) {
    (
        ui.get_edge_panel_x(),
        ui.get_edge_panel_y(),
        ui.get_edge_panel_width(),
        ui.get_edge_panel_height(),
    )
}

fn open_edge(ui: &OverlayFixture) {
    ui.invoke_focus_edge();
    key(ui, Key::Return);
    assert_eq!(ui.get_edge_state(), KitCopyState::Manual);
    assert!(ui.get_edge_open());
}

#[test]
fn copy_fallback_flips_above_near_the_bottom_edge() {
    let ui = fixture();
    let trigger_top = 400.;
    ui.set_edge_x(100.);
    ui.set_edge_y(trigger_top);
    advance(0);
    open_edge(&ui);
    assert!(ui.get_edge_manual_focused(), "focus moves into the popover");
    assert!(ui.get_edge_panel_above());
    let placed = edge_panel(&ui);
    assert!(
        placed.1 + placed.3 <= trigger_top - 6.,
        "the flipped panel ends above the trigger"
    );
    assert_eq!(placed.0, 100., "anchored at the trigger's start");
    assert_panel_rendered_at(&ui, "Copy the edge ID", placed);

    key(&ui, Key::Escape);
    assert!(!ui.get_edge_open());
    assert_eq!(ui.get_edge_state(), KitCopyState::Idle);
    assert!(
        ui.get_edge_button_focused(),
        "Escape returns focus to the copy button"
    );
    assert!(!ui.get_edge_manual_focused());
}

#[test]
fn copy_fallback_shifts_inside_the_right_edge() {
    let ui = fixture();
    ui.set_edge_x(480.);
    ui.set_edge_y(60.);
    advance(0);
    open_edge(&ui);
    assert!(!ui.get_edge_panel_above());
    let placed = edge_panel(&ui);
    assert_eq!(placed.2, 340.);
    assert_eq!(
        placed.0 + placed.2,
        WINDOW.0 - 8.,
        "shifted left to the margin"
    );
    assert!(placed.1 > 60. + 6., "still opens below the trigger");
    assert_panel_rendered_at(&ui, "Copy the edge ID", placed);

    // The close action behaves like Escape.
    let close = ElementHandle::find_by_accessible_label(&ui, "Close")
        .find(|node| node.accessible_role() == Some(AccessibleRole::Button))
        .expect("the popover's Close button");
    close.invoke_accessible_default_action();
    advance(0);
    assert!(!ui.get_edge_open());
    assert_eq!(ui.get_edge_state(), KitCopyState::Idle);
    assert!(ui.get_edge_button_focused());
}

#[test]
fn copy_fallback_is_not_clipped_by_its_container() {
    let ui = fixture();
    ui.invoke_focus_clipped();
    key(&ui, Key::Return);
    assert!(ui.get_clipped_open());
    assert!(ui.get_clipped_manual_focused());
    let placed = (
        ui.get_clipped_panel_x(),
        ui.get_clipped_panel_y(),
        ui.get_clipped_panel_width(),
        ui.get_clipped_panel_height(),
    );
    // The container is 60x34 px at (300, 200); the panel is far larger than it.
    assert_eq!(placed.2, 340.);
    assert!(placed.3 > 34.);
    assert_panel_rendered_at(&ui, "Copy the clipped ID", placed);
    let field = ElementHandle::find_by_accessible_label(&ui, "Copy the clipped ID")
        .find(|node| node.accessible_role() == Some(AccessibleRole::TextInput))
        .expect("the selectable ID field");
    assert_eq!(field.accessible_value().as_deref(), Some("clipped-724e"));
    assert!(field.size().width > 60.);
    // A press on the composited panel, outside the 60x34 container, stays in the popover.
    let (px, py) = (placed.0 + placed.2 - 20., placed.1 + placed.3 - 6.);
    assert!(px > 360. || py > 234.);
    pointer(&ui, px, py, true);
    pointer(&ui, px, py, false);
    assert!(ui.get_clipped_open(), "the panel received its own press");
    ui.invoke_focus_clipped();
    key(&ui, Key::Return);
    assert!(ui.get_clipped_manual_focused());
    key(&ui, Key::Escape);
    assert!(!ui.get_clipped_open());
}

#[test]
fn copy_fallback_closes_on_outside_press() {
    let ui = fixture();
    ui.set_edge_x(200.);
    ui.set_edge_y(60.);
    advance(0);
    open_edge(&ui);
    pointer(&ui, 30., 420., true);
    pointer(&ui, 30., 420., false);
    assert!(!ui.get_edge_open());
    assert_eq!(ui.get_edge_state(), KitCopyState::Idle);
}

#[test]
fn copy_id_confirms_result_or_provides_a_real_selection() {
    let ui = fixture();
    let writes = Rc::new(RefCell::new(Vec::new()));
    let recorded = writes.clone();
    ui.on_write_id(move |id| {
        copy_id(
            &mut |text: &str| {
                recorded.borrow_mut().push(text.to_owned());
                Ok::<_, ()>(())
            },
            &id,
        )
    });
    ui.invoke_focus_copy();
    key(&ui, Key::Return);
    assert_eq!(&*writes.borrow(), &["task-724e"]);
    assert_eq!(ui.get_copy_state(), KitCopyState::Copied);
    let copy_announcements = ElementHandle::find_by_accessible_label(&ui, "ID copied")
        .filter(|node| node.accessible_live_region() == Some(AccessibleLiveness::Polite))
        .count();
    assert_eq!(copy_announcements, 1);
    advance(1599);
    assert_eq!(ui.get_copy_state(), KitCopyState::Copied);
    advance(1);
    assert_eq!(ui.get_copy_state(), KitCopyState::Idle);

    ui.on_write_id(|id| copy_id(&mut |_: &str| Err(()), &id));
    key(&ui, Key::Return);
    assert_eq!(ui.get_copy_state(), KitCopyState::Manual);
    assert!(ui.get_manual_open());
    assert!(ui.get_manual_focused());
    assert!(ElementHandle::find_by_accessible_label(&ui, "ID copied")
        .next()
        .is_none());
    let failure_announcements = ElementHandle::find_by_accessible_label(&ui, MANUAL)
        .filter(|node| node.accessible_live_region() == Some(AccessibleLiveness::Polite))
        .count();
    assert_eq!(failure_announcements, 1, "the failure is announced once");
    // Anchored below the 240 px trigger component, but not limited to its width.
    assert!(!ui.get_manual_above());
    assert_eq!(ui.get_manual_x(), 10.);
    assert!(ui.get_manual_y() > 250.);
    assert_eq!(ui.get_manual_width(), 340.);
    assert_panel_rendered_at(
        &ui,
        MANUAL,
        (
            ui.get_manual_x(),
            ui.get_manual_y(),
            ui.get_manual_width(),
            ui.get_manual_height(),
        ),
    );
    with_control(&ui, "c"); // The native read-only field receives Ctrl+C.
    ui.invoke_focus_sink();
    with_control(&ui, "v");
    assert_eq!(ui.get_clipboard_sink(), "task-724e");

    ui.invoke_focus_copy();
    key(&ui, Key::Return);
    key(&ui, Key::Escape);
    assert_eq!(ui.get_copy_state(), KitCopyState::Idle);
    assert!(ui.get_copy_focused());
    key(&ui, Key::Return);
    ui.set_copy_value("replacement".into());
    advance(0);
    assert_eq!(ui.get_copy_state(), KitCopyState::Idle);
    assert!(ui.get_copy_focused());
}

#[test]
fn dialog_and_sheet_are_mounted_until_their_closing_motion_finishes() {
    let ui = fixture();
    key(&ui, Key::Tab);
    ui.set_live_dialog(true);
    advance(0);
    assert!(ui.get_dialog_presented());
    assert!(ui.get_dialog_animating());
    advance(150);
    assert!(!ui.get_dialog_animating());

    // Tab can reach the child but must never activate the covered opener.
    key(&ui, Key::Tab); // Close
    key(&ui, Key::Tab); // Confirm
    key(&ui, Key::Return);
    assert_eq!(ui.get_modal_activations(), 1);
    assert_eq!(ui.get_background_activations(), 0);
    key(&ui, Key::Escape);
    assert!(!ui.get_live_dialog());
    assert!(ui.get_dialog_presented());
    advance(150);
    assert!(!ui.get_dialog_presented());
    assert!(ui.get_opener_focused());

    ui.set_live_sheet(true);
    advance(0);
    advance(180);
    assert!(ui.get_sheet_presented());
    pointer(&ui, 12., 12., true);
    pointer(&ui, 12., 12., false);
    assert!(!ui.get_live_sheet());
    assert!(ui.get_sheet_presented());
    advance(180);
    assert!(!ui.get_sheet_presented());
    assert_eq!(ui.get_background_activations(), 0);
}

#[test]
fn sheet_content_renders_inside_the_sheet_panel() {
    // Regression: KitSheet inherited KitDialog, so its children were added to the
    // inherited root instead of the dialog's slot and painted outside the sheet.
    let ui = fixture();
    ui.set_live_sheet(true);
    advance(0);
    advance(180);
    assert!(ui.get_sheet_presented());
    // The 130 px panel spans y 310..440 of the 440 px window; below the 66 px header
    // (14 + 44 px touch close button + 8) the body starts at y 376 + 2 px block gap.
    pointer(&ui, 260., 392., true);
    pointer(&ui, 260., 392., false);
    assert_eq!(ui.get_sheet_activations(), 1);
    assert!(
        ui.get_live_sheet(),
        "a press on the sheet's own content keeps it open"
    );
    assert_eq!(ui.get_background_activations(), 0);
}

#[test]
fn overlays_share_change_only_motion_and_disable_travel_when_reduced() {
    let ui = fixture();
    assert!(!ui.get_moving());
    ui.set_endpoint(0.);
    ui.set_revision(0);
    advance(0);
    assert!(!ui.get_moving());
    ui.set_endpoint(1.);
    advance(0);
    assert!(ui.get_moving());
    assert_eq!(ui.get_motion_duration(), 280);
    advance(140);
    assert!((ui.get_travel() - 0.5).abs() < 0.01);
    ui.global::<MotionTokens>().set_suspended(true);
    advance(0); // Apply the suspension notification at the current clock time.
    advance(800);
    assert!((ui.get_travel() - 0.5).abs() < 0.01);
    ui.global::<MotionTokens>().set_suspended(false);
    advance(0);
    advance(140);
    assert!(!ui.get_moving());
    assert_eq!(ui.get_travel(), 1.);
    ui.global::<Theme>().set_reduced_motion(true);
    ui.set_endpoint(0.25);
    advance(0);
    assert!(!ui.get_moving());
    assert_eq!(ui.get_travel(), 0.25);
    ui.set_motion_kind(MotionKind::Status);
    ui.set_revision(1);
    advance(0);
    assert!(ui.get_moving());
    assert_eq!(ui.get_old_alpha(), 1.);
    assert_eq!(ui.get_new_alpha(), 0.);
    assert_eq!(ui.get_travel(), 0.25);
    advance(120);
    assert!(!ui.get_moving());
    assert_eq!(ui.get_old_alpha(), 0.);
    assert_eq!(ui.get_new_alpha(), 1.);
}

#[test]
fn content_transition_uses_the_named_motion_presets() {
    let ui = fixture();
    let cases = [
        (MotionKind::PanelDock, 180, 0),
        (MotionKind::PanelGiveWay, 180, 0),
        (MotionKind::PageSwitch, 150, 120),
        (MotionKind::TabSwitch, 150, 120),
        (MotionKind::Dialog, 150, 120),
        (MotionKind::Menu, 120, 120),
        (MotionKind::Sheet, 180, 120),
        (MotionKind::ListInsert, 150, 120),
        (MotionKind::ListRemove, 150, 120),
        (MotionKind::ListReorder, 180, 0),
        (MotionKind::Status, 150, 120),
        (MotionKind::BoardCrossing, 280, 0),
    ];
    for (kind, normal, reduced) in cases {
        ui.set_motion_kind(kind);
        assert_eq!(ui.get_motion_duration(), normal);
        assert!(
            !ui.get_moving(),
            "policy change without a new endpoint or revision"
        );
        ui.global::<Theme>().set_reduced_motion(true);
        assert_eq!(ui.get_motion_duration(), reduced);
        assert!(!ui.get_moving());
        ui.global::<Theme>().set_reduced_motion(false);
    }
}

/// A rendered box in window coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Area {
    fn of(node: &ElementHandle) -> Self {
        let at = node.absolute_position();
        let size = node.size();
        Area {
            x: at.x,
            y: at.y,
            w: size.width,
            h: size.height,
        }
    }
    fn right(self) -> f32 {
        self.x + self.w
    }
    fn bottom(self) -> f32 {
        self.y + self.h
    }
}

fn assert_near(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() < 0.01,
        "{what}: {actual} != {expected}"
    );
}

fn labelled(ui: &OverlayFixture, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|node| node.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} named {label}"))
}

/// The painted New tab box of the strip spanning `top..bottom`.
fn add_box(ui: &OverlayFixture, top: f32, bottom: f32) -> Area {
    ElementHandle::find_by_element_id(ui, "KitTabStrip::add-box")
        .map(|node| Area::of(&node))
        .find(|area| area.y >= top && area.bottom() <= bottom)
        .expect("the painted New tab box")
}

const EDGE: f32 = 0.5;
// The touch strip is painted from 380 to 418 (38 px, as on the desktop); its targets
// span 380..424: 6 px into the strip's top padding and 6 px past its bottom edge.
const TOUCH_TOP: f32 = 380.;
const TOUCH_BOTTOM: f32 = 424.;
const TOUCH_STRIP: f32 = 38.;
const NONE: [&str; 0] = [];

/// A real press and release at (x, y) on the touch strip; returns every action it caused.
fn touch_tap(ui: &OverlayFixture, x: f32, y: f32) -> Vec<String> {
    ui.set_touch_active(SharedString::new());
    ui.set_touch_closed(SharedString::new());
    let before = ui.get_touch_new();
    pointer(ui, x, y, true);
    pointer(ui, x, y, false);
    let mut hits = Vec::new();
    let active = ui.get_touch_active();
    if !active.is_empty() {
        hits.push(format!("select {active}"));
    }
    let closed = ui.get_touch_closed();
    if !closed.is_empty() {
        hits.push(format!("close {closed}"));
    }
    if ui.get_touch_new() != before {
        hits.push("new".to_owned());
    }
    hits
}

/// The same for the pointer strip.
fn pointer_tap(ui: &OverlayFixture, x: f32, y: f32) -> Vec<String> {
    ui.set_active_tab(SharedString::new());
    ui.set_closed_tab(SharedString::new());
    let before = ui.get_new_tabs();
    pointer(ui, x, y, true);
    pointer(ui, x, y, false);
    let mut hits = Vec::new();
    let active = ui.get_active_tab();
    if !active.is_empty() {
        hits.push(format!("select {active}"));
    }
    let closed = ui.get_closed_tab();
    if !closed.is_empty() {
        hits.push(format!("close {closed}"));
    }
    if ui.get_new_tabs() != before {
        hits.push("new".to_owned());
    }
    hits
}

fn one(action: String) -> Vec<String> {
    vec![action]
}

#[test]
fn touch_tab_strip_gives_every_tab_action_a_full_disjoint_target() {
    let ui = fixture();
    // The painted strip keeps the webview's 38 px on touch.
    assert_eq!(ui.get_touch_tab_height(), TOUCH_STRIP);
    let ids = ["alpha", "beta", "gamma"];
    let titles = ["Alpha", "Beta", "Gamma"];
    let tabs: Vec<Area> = titles
        .iter()
        .map(|title| Area::of(&labelled(&ui, title, AccessibleRole::Tab)))
        .collect();
    let closes: Vec<Area> = titles
        .iter()
        .map(|title| {
            Area::of(&labelled(
                &ui,
                &format!("Close {title}"),
                AccessibleRole::Button,
            ))
        })
        .collect();
    let add = add_box(&ui, TOUCH_TOP, TOUCH_BOTTOM);

    // Painted sizes and places stay the desktop ones: 32 px tabs 6 px below the strip's
    // top and attached to its bottom, 20 px Close boxes centred on the tab and 4 px from
    // its end, a 26 px New tab box centred in the strip.
    for (tab, close) in tabs.iter().zip(&closes) {
        assert_eq!((tab.y, tab.h), (TOUCH_TOP + 6., 32.));
        assert_eq!(tab.bottom(), TOUCH_TOP + TOUCH_STRIP);
        assert_eq!((close.w, close.h), (20., 20.));
        assert_eq!(close.y, tab.y + 6.);
        assert_near(close.x, tab.right(), "Close follows the label area");
    }
    assert_eq!((add.w, add.h), (26., 26.));
    assert_eq!(add.y, TOUCH_TOP + 6.);
    // Only the transparent gaps widen: the next tab starts 8 px after the 4 px end gap.
    for i in 0..2 {
        let after_close = closes[i].right() + 4. + 8.;
        assert_near(
            tabs[i + 1].x,
            after_close,
            "gap widened by the Close overhang",
        );
    }
    assert_near(tabs[0].x, 14., "first tab after the 4 px strip padding");

    let mid = (TOUCH_TOP + TOUCH_BOTTOM) / 2.;
    let new_target = Area {
        x: add.x - 9.,
        y: TOUCH_TOP,
        w: 44.,
        h: 44.,
    };
    for i in 0..3 {
        let (tab, close) = (tabs[i], closes[i]);
        // The name target stops where Close's begins (12 px before the painted Close box).
        let select = Area {
            x: tab.x,
            y: TOUCH_TOP,
            w: tab.w - 12.,
            h: 44.,
        };
        let shut = Area {
            x: close.x - 12.,
            y: TOUCH_TOP,
            w: 44.,
            h: 44.,
        };
        assert!(
            select.w >= 44.,
            "selection target of {} is {} px wide",
            ids[i],
            select.w
        );
        assert_near(
            select.right(),
            shut.x,
            "selection target ends where Close's begins",
        );
        let next = if i < 2 { tabs[i + 1].x } else { new_target.x };
        assert_near(
            shut.right(),
            next,
            "Close target ends where the next target begins",
        );

        let selected = one(format!("select {}", ids[i]));
        let closed = one(format!("close {}", ids[i]));
        let before = if i == 0 {
            Vec::new()
        } else {
            one(format!("close {}", ids[i - 1]))
        };
        let after = if i < 2 {
            one(format!("select {}", ids[i + 1]))
        } else {
            one("new".to_owned())
        };

        // Tab selection: every edge of the full-height target.
        let x = select.x + select.w / 2.;
        assert_eq!(
            touch_tap(&ui, select.x + EDGE, mid),
            selected,
            "left edge of {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, select.x - EDGE, mid),
            before,
            "left of {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, select.right() - EDGE, mid),
            selected,
            "right edge of {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, x, TOUCH_TOP + EDGE),
            selected,
            "top edge of {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, x, TOUCH_TOP - EDGE),
            NONE,
            "above {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, x, TOUCH_BOTTOM - EDGE),
            selected,
            "bottom edge of {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, x, TOUCH_BOTTOM + EDGE),
            NONE,
            "below {}",
            ids[i]
        );

        // Close: a 44 px target around the unchanged 20 px box.
        let x = close.x + close.w / 2.;
        assert_eq!(
            touch_tap(&ui, shut.x + EDGE, mid),
            closed,
            "left edge of Close {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, shut.right() - EDGE, mid),
            closed,
            "right edge of Close {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, shut.right() + EDGE, mid),
            after,
            "right of Close {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, x, TOUCH_TOP + EDGE),
            closed,
            "top edge of Close {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, x, TOUCH_TOP - EDGE),
            NONE,
            "above Close {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, x, TOUCH_BOTTOM - EDGE),
            closed,
            "bottom edge of Close {}",
            ids[i]
        );
        assert_eq!(
            touch_tap(&ui, x, TOUCH_BOTTOM + EDGE),
            NONE,
            "below Close {}",
            ids[i]
        );
    }

    // New tab: a 44 px target around the unchanged 26 px box.
    let added = one("new".to_owned());
    let x = add.x + add.w / 2.;
    assert_eq!(touch_tap(&ui, new_target.x + EDGE, mid), added);
    assert_eq!(touch_tap(&ui, new_target.right() - EDGE, mid), added);
    assert_eq!(touch_tap(&ui, new_target.right() + EDGE, mid), NONE);
    assert_eq!(touch_tap(&ui, x, TOUCH_TOP + EDGE), added);
    assert_eq!(touch_tap(&ui, x, TOUCH_TOP - EDGE), NONE);
    assert_eq!(touch_tap(&ui, x, TOUCH_BOTTOM - EDGE), added);
    assert_eq!(touch_tap(&ui, x, TOUCH_BOTTOM + EDGE), NONE);
}

#[test]
fn pointer_tab_strip_keeps_webview_geometry_and_painted_hit_boxes() {
    let ui = fixture();
    // The touch strip on a pointer layout returns to the desktop geometry too.
    ui.set_tab_touch(false);
    advance(0);
    assert_eq!(ui.get_touch_tab_height(), 38.);
    let alpha = Area::of(&labelled(&ui, "Alpha", AccessibleRole::Tab));
    let close_alpha = Area::of(&labelled(&ui, "Close Alpha", AccessibleRole::Button));
    assert_eq!((alpha.y, alpha.h), (TOUCH_TOP + 6., 32.));
    assert_near(
        close_alpha.x,
        alpha.right(),
        "Close follows the label area directly",
    );
    assert_eq!(close_alpha.y, TOUCH_TOP + 12.);

    let (top, bottom) = (80., 118.);
    assert_eq!(ui.get_tab_height(), bottom - top);
    let ids = ["one", "two", "three"];
    let titles = ["First", "Second", "Third"];
    let tabs: Vec<Area> = titles
        .iter()
        .map(|title| Area::of(&labelled(&ui, title, AccessibleRole::Tab)))
        .collect();
    let closes: Vec<Area> = titles
        .iter()
        .map(|title| {
            Area::of(&labelled(
                &ui,
                &format!("Close {title}"),
                AccessibleRole::Button,
            ))
        })
        .collect();
    let add = add_box(&ui, top, bottom);
    assert_near(tabs[0].x, 14., "first tab after the 4 px strip padding");
    for i in 0..3 {
        let (tab, close) = (tabs[i], closes[i]);
        assert_eq!((tab.y, tab.h), (top + 6., 32.), "tab {}", ids[i]);
        assert!(tab.w + 24. >= 84., "tab {} keeps the 84 px minimum", ids[i]);
        assert_near(close.x, tab.right(), "Close follows the label area");
        assert_eq!((close.y, close.w, close.h), (top + 12., 20., 20.));
        let next = if i < 2 { tabs[i + 1].x } else { add.x - 2. };
        assert_near(next, close.right() + 4., "4 px after Close ends the tab");

        // Hit regions are exactly the painted boxes.
        let selected = one(format!("select {}", ids[i]));
        let closed = one(format!("close {}", ids[i]));
        let mid = tab.y + tab.h / 2.;
        let x = tab.x + tab.w / 2.;
        assert_eq!(pointer_tap(&ui, tab.x + EDGE, mid), selected);
        assert_eq!(pointer_tap(&ui, close.x - EDGE, mid), selected);
        assert_eq!(pointer_tap(&ui, x, tab.y + EDGE), selected);
        assert_eq!(
            pointer_tap(&ui, x, tab.y - EDGE),
            NONE,
            "the strip's top padding"
        );
        assert_eq!(pointer_tap(&ui, x, tab.bottom() - EDGE), selected);
        assert_eq!(pointer_tap(&ui, x, tab.bottom() + EDGE), NONE);
        let x = close.x + close.w / 2.;
        assert_eq!(pointer_tap(&ui, close.x + EDGE, mid), closed);
        assert_eq!(pointer_tap(&ui, close.right() - EDGE, mid), closed);
        assert_eq!(
            pointer_tap(&ui, close.right() + EDGE, mid),
            NONE,
            "the 4 px end gap"
        );
        assert_eq!(pointer_tap(&ui, x, close.y - EDGE), NONE);
        assert_eq!(pointer_tap(&ui, x, close.y + EDGE), closed);
        assert_eq!(pointer_tap(&ui, x, close.bottom() - EDGE), closed);
        assert_eq!(pointer_tap(&ui, x, close.bottom() + EDGE), NONE);
    }
    assert_eq!((add.y, add.w, add.h), (top + 6., 26., 26.));
    let added = one("new".to_owned());
    let (x, y) = (add.x + add.w / 2., add.y + add.h / 2.);
    assert_eq!(pointer_tap(&ui, add.x + EDGE, y), added);
    assert_eq!(pointer_tap(&ui, add.x - EDGE, y), NONE, "the 2 px gap");
    assert_eq!(pointer_tap(&ui, add.right() - EDGE, y), added);
    assert_eq!(pointer_tap(&ui, add.right() + EDGE, y), NONE);
    assert_eq!(pointer_tap(&ui, x, add.y + EDGE), added);
    assert_eq!(pointer_tap(&ui, x, add.y - EDGE), NONE);
    assert_eq!(pointer_tap(&ui, x, add.bottom() - EDGE), added);
    assert_eq!(pointer_tap(&ui, x, add.bottom() + EDGE), NONE);
}

fn short_fixture() -> ShortCopyFixture {
    init_no_event_loop();
    let ui = ShortCopyFixture::new().unwrap();
    ui.show().unwrap();
    advance(0);
    ui
}

fn short_key(ui: &ShortCopyFixture, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    advance(0);
}

fn short_click(ui: &ShortCopyFixture, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    advance(0);
}

/// Where the single open popover is actually composited, in window coordinates.
fn popup_origin(window: &slint::Window) -> (f32, f32) {
    let inner = WindowInner::from_pub(window);
    let popups = inner.active_popups();
    assert_eq!(popups.len(), 1, "exactly one popover is open");
    match &popups[0].location {
        PopupWindowLocation::ChildWindow(at) => (at.x, at.y),
        PopupWindowLocation::TopLevel(_) => panic!("testing backend uses child popups"),
    }
}

fn short_panel(ui: &ShortCopyFixture) -> Area {
    Area {
        x: ui.get_panel_x(),
        y: ui.get_panel_y(),
        w: ui.get_panel_width(),
        h: ui.get_panel_height(),
    }
}

/// A popover control's box in window coordinates (ElementHandle positions inside a
/// popup are popup-relative).
fn in_popup(ui: &ShortCopyFixture, label: &str, role: AccessibleRole) -> Area {
    let node = ElementHandle::find_by_accessible_label(ui, label)
        .find(|node| node.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} named {label} in the popover"));
    let (ox, oy) = popup_origin(ui.window());
    let local = Area::of(&node);
    Area {
        x: ox + local.x,
        y: oy + local.y,
        ..local
    }
}

fn assert_within(inner: Area, outer: Area, what: &str) {
    assert!(
        inner.x >= outer.x - 0.01
            && inner.y >= outer.y - 0.01
            && inner.right() <= outer.right() + 0.01
            && inner.bottom() <= outer.bottom() + 0.01,
        "{what}: {inner:?} is not inside {outer:?}"
    );
}

fn open_short(ui: &ShortCopyFixture) {
    ui.invoke_focus_copy();
    short_key(ui, Key::Return);
    assert_eq!(ui.get_state(), KitCopyState::Manual);
    assert!(ui.get_open());
    assert!(
        ui.get_field_focused(),
        "focus moves into the popover's ID field"
    );
}

const SHORT_MESSAGE: &str = "Copy the short ID";

#[test]
fn constrained_copy_fallback_keeps_the_id_and_close_reachable() {
    let ui = short_fixture();
    // KitWindow is the window-level integration: no per-instance viewport binding.
    assert!(ui.get_known());
    assert_eq!(ui.global::<KitViewport>().get_width(), 300.);
    assert_eq!(ui.global::<KitViewport>().get_height(), 100.);

    open_short(&ui);
    assert!(
        ui.get_scrolls(),
        "the natural content is taller than the window allows"
    );
    let panel = short_panel(&ui);
    // Capped to the window less its 8 px margins and shifted inside it.
    assert_eq!(
        panel,
        Area {
            x: 8.,
            y: 8.,
            w: 284.,
            h: 84.
        }
    );
    assert_eq!(
        popup_origin(ui.window()),
        (panel.x, panel.y),
        "composited where placed"
    );
    let window = Area {
        x: 0.,
        y: 0.,
        w: 300.,
        h: 100.,
    };
    let rendered = in_popup(&ui, SHORT_MESSAGE, AccessibleRole::Groupbox);
    assert_eq!(rendered, panel, "the rendered panel");
    assert_within(rendered, window, "panel");

    // The ID field and Close are fully visible inside the panel from the start.
    let field = in_popup(&ui, SHORT_MESSAGE, AccessibleRole::TextInput);
    let close = in_popup(&ui, "Close", AccessibleRole::Button);
    assert_within(field, panel, "ID field");
    assert_within(close, panel, "Close");

    // Keyboard: Tab reaches Close and Return closes, returning focus to the button.
    short_key(&ui, Key::Tab);
    assert!(
        ui.get_close_focused(),
        "Tab moves from the ID field to Close"
    );
    assert!(!ui.get_field_focused());
    assert_within(
        in_popup(&ui, "Close", AccessibleRole::Button),
        panel,
        "focused Close",
    );
    short_key(&ui, Key::Return);
    assert!(!ui.get_open());
    assert_eq!(ui.get_state(), KitCopyState::Idle);
    assert!(
        ui.get_button_focused(),
        "Close returns focus to the copy button"
    );

    // Pointer: the field takes a press, and a press on Close closes.
    open_short(&ui);
    short_key(&ui, Key::Tab);
    assert!(ui.get_close_focused());
    let field = in_popup(&ui, SHORT_MESSAGE, AccessibleRole::TextInput);
    short_click(&ui, field.x + field.w / 2., field.y + field.h / 2.);
    assert!(ui.get_open(), "a press inside the popover keeps it open");
    assert!(ui.get_field_focused(), "the ID field takes a pointer press");
    let close = in_popup(&ui, "Close", AccessibleRole::Button);
    short_click(&ui, close.x + close.w / 2., close.y + close.h / 2.);
    assert!(!ui.get_open());
    assert_eq!(ui.get_state(), KitCopyState::Idle);
    assert!(ui.get_button_focused());

    // A shorter window: the tracker follows the window's size and the panel shrinks with
    // it. The fixture's size is fixed, so the resize goes through its height binding.
    ui.set_window_height(90.);
    ui.window().set_size(slint::LogicalSize::new(300., 90.));
    advance(0);
    assert_eq!(ui.global::<KitViewport>().get_height(), 90.);
    open_short(&ui);
    let panel = short_panel(&ui);
    assert_eq!(
        panel,
        Area {
            x: 8.,
            y: 8.,
            w: 284.,
            h: 74.
        }
    );
    assert_eq!(popup_origin(ui.window()), (panel.x, panel.y));
    assert_within(
        in_popup(&ui, SHORT_MESSAGE, AccessibleRole::TextInput),
        panel,
        "ID field",
    );
    assert_within(
        in_popup(&ui, "Close", AccessibleRole::Button),
        panel,
        "Close",
    );

    // Escape returns focus to the copy button.
    short_key(&ui, Key::Escape);
    assert!(!ui.get_open());
    assert_eq!(ui.get_state(), KitCopyState::Idle);
    assert!(
        ui.get_button_focused(),
        "Escape returns focus to the copy button"
    );
}
