//! Native-only narrow-window panels (owner-approved concept 1): docking thresholds,
//! give-way order, the slide-over sheet (width, Escape and scrim close with focus
//! return), the phone page stack and reduced motion. Real input through Slint's
//! testing backend; time from its mock clock.

use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleRole, ElementHandle,
};
use i_slint_core::window::{PopupWindowLocation, WindowInner};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, SharedString};
use std::time::Duration;

slint::slint! {
    #[edition = "1.19"]
    import { Theme, Metrics } from "../ui/tokens.slint";
    import { KitButton } from "../ui/kit/controls/index.slint";
    import { InputScope } from "../ui/kit/overlays/index.slint";
    import { KitPane, KitPanePresentation, KitPanelRules, KitPanelHost, KitEdgeSheet, KitStackPage,
             KitPanelDock } from "../ui/kit/panels/index.slint";
    export { Theme, KitPane, KitPanePresentation, KitPanelRules }

    // A sheet inside a conditional sub-tree, opened after construction.
    export component NestedSheetFixture inherits Window {
        width: 800px;
        height: 600px;
        in-out property <bool> open;
        in-out property <length> width-in: 500px;
        VerticalLayout {
            padding-left: 40px;
            padding-top: 30px;
            alignment: start;
            if root.width-in >= 400px: VerticalLayout {
                spacing: 20px;
                Rectangle { height: 50px; }
                Rectangle {
                    width: root.width-in;
                    height: 300px;
                    KitEdgeSheet { open: root.open; title: "Nested"; }
                }
            }
        }
    }

    export component PanelsFixture inherits Window {
        width: 1800px;
        height: 700px;
        in-out property <length> frame-width: 1280px;
        in-out property <length> sidebar-width: 272px;
        in-out property <length> frame-x: 0px;
        in-out property <length> frame-y: 0px;
        in-out property <bool> sidebar-open <=> host.sidebar-open;
        in-out property <bool> inspector-open <=> host.inspector-open;
        in-out property <bool> detail-open <=> host.detail-open;
        out property <bool> phone: host.phone;
        out property <KitPanePresentation> sidebar: host.presentation(KitPane.sidebar);
        out property <KitPanePresentation> inspector: host.presentation(KitPane.inspector);
        out property <KitPanePresentation> detail: host.presentation(KitPane.detail);
        out property <KitPanePresentation> conversation: host.presentation(KitPane.conversation);
        out property <length> conversation-width: host.conversation-width;
        out property <length> laid-out-conversation: conv.width;
        out property <KitPane> sheet-pane: host.sheet-pane;
        out property <KitPane> displayed-sheet-pane: host.displayed-sheet-pane;
        out property <KitPane> top-page: host.top-page;
        out property <bool> sheet-presented: sheet.presented;
        out property <bool> sheet-animating: sheet.animating;
        out property <length> sheet-width: sheet.sheet-width;
        out property <length> sheet-x: sheet.sheet-x;
        out property <length> sheet-rest-x: sheet.rest-x;
        out property <float> scrim-opacity: sheet.scrim-opacity;
        out property <length> inspector-occupied: inspector-dock.occupied;
        out property <bool> inspector-animating: inspector-dock.animating;
        out property <bool> opener-focused: inspector-opener.has-focus;
        out property <bool> sidebar-opener-focused: sidebar-opener.has-focus;
        out property <int> sheet-child-activations;
        out property <int> background-activations;
        out property <string> restored;

        public function open(pane: KitPane) { host.open(pane); }
        public function toggle(pane: KitPane) { host.toggle(pane); }
        public function back() { host.back(); }
        callback focus-inspector-opener();
        focus-inspector-opener => { inspector-opener.focus-control(); }

        host := KitPanelHost {
            window-width: root.frame-width;
            sidebar-width: root.sidebar-width;
            restore-focus(pane) => {
                root.restored = pane == KitPane.inspector ? "inspector"
                    : pane == KitPane.detail ? "detail"
                    : pane == KitPane.sidebar ? "sidebar" : "conversation";
                if (pane == KitPane.sidebar) { sidebar-opener.focus-control(); }
                else { inspector-opener.focus-control(); }
            }
        }

        forward-focus: scope;
        scope := InputScope {
            frame := Rectangle {
                x: root.frame-x;
                y: root.frame-y;
                width: root.frame-width;
                height: root.height - root.frame-y;
                visible: !host.phone;
                HorizontalLayout {
                    KitPanelDock {
                        docked: host.sidebar-docked;
                        panel-width: root.sidebar-width;
                        kind: host.dock-kind;
                    }
                    conv := Rectangle {
                        background: Theme.canvas;
                        TouchArea { clicked => { root.background-activations += 1; } }
                        sidebar-opener := KitButton {
                            x: 10px; y: 10px; width: 100px;
                            label: "Tasks";
                            activated => { host.toggle(KitPane.sidebar); }
                        }
                        inspector-opener := KitButton {
                            x: 120px; y: 10px; width: 100px;
                            label: "Inspector";
                            activated => { host.toggle(KitPane.inspector); }
                        }
                    }
                    inspector-dock := KitPanelDock {
                        end-side: true;
                        docked: host.inspector-docked;
                        panel-width: Metrics.inspector-width;
                        kind: host.dock-kind;
                    }
                    KitPanelDock {
                        end-side: true;
                        docked: host.detail-docked;
                        panel-width: Metrics.detail-width;
                        kind: host.dock-kind;
                    }
                }
                sheet := KitEdgeSheet {
                    x: 0px;
                    y: 0px;
                    width: parent.width;
                    height: parent.height;
                    open: host.sheet-open;
                    end-side: host.sheet-end-side;
                    panel-width: host.sheet-width;
                    title: "Inspector";
                    close-label: "Close inspector";
                    close-requested => { host.dismiss-sheet(); }
                    closed => { host.sheet-closed(); }
                    KitButton {
                        x: 10px; y: 10px; width: 120px;
                        label: "Sheet child";
                        activated => { root.sheet-child-activations += 1; }
                    }
                }
            }
            if host.phone: Rectangle {
                x: 0px;
                y: 0px;
                width: root.frame-width;
                height: root.height;
                KitStackPage {
                    title: "Tasks";
                    can-go-back: false;
                    shown: host.in-stack(KitPane.sidebar);
                }
                KitStackPage {
                    title: "Conversation";
                    shown: host.in-stack(KitPane.conversation);
                    back => { host.back(); }
                }
                KitStackPage {
                    title: "Inspector";
                    shown: host.in-stack(KitPane.inspector);
                    back => { host.back(); }
                }
                KitStackPage {
                    title: "Detail";
                    shown: host.in-stack(KitPane.detail);
                    back => { host.back(); }
                }
            }
        }
    }
}

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

thread_local! {
    static PLATFORM: () = init_no_event_loop();
}

fn fixture(width: f32) -> PanelsFixture {
    PLATFORM.with(|_| ());
    let ui = PanelsFixture::new().unwrap();
    ui.global::<Theme>().set_reduced_motion(false);
    ui.set_frame_width(width);
    ui.show().unwrap();
    advance(0);
    ui
}

fn key(ui: &PanelsFixture, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    advance(0);
}

fn tap(ui: &PanelsFixture, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    advance(0);
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    advance(0);
}

fn set_width(ui: &PanelsFixture, width: f32) {
    ui.set_frame_width(width);
    advance(0);
    advance(400);
}

use KitPanePresentation as P;

#[test]
fn sidebar_docks_from_832_px() {
    let ui = fixture(831.);
    assert_eq!(ui.get_sidebar(), P::Hidden);
    assert_eq!(ui.get_conversation_width(), 831.);
    set_width(&ui, 832.);
    assert_eq!(ui.get_sidebar(), P::Docked);
    assert_eq!(ui.get_conversation_width(), 560.);
    assert_eq!(ui.get_laid_out_conversation(), 560.);
}

#[test]
fn inspector_docks_from_1172_px_beside_the_sidebar() {
    let ui = fixture(1171.);
    ui.set_inspector_open(true);
    advance(0);
    advance(400);
    assert_eq!(ui.get_sidebar(), P::Docked);
    assert_eq!(
        ui.get_inspector(),
        P::Hidden,
        "the inspector gives way first"
    );
    set_width(&ui, 1172.);
    assert_eq!(ui.get_inspector(), P::Docked);
    assert_eq!(ui.get_conversation_width(), 560.);
    assert_eq!(ui.get_laid_out_conversation(), 560.);
}

#[test]
fn detail_docks_from_1732_px_and_gives_way_first() {
    let ui = fixture(1731.);
    ui.set_inspector_open(true);
    ui.set_detail_open(true);
    advance(0);
    advance(400);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector(), ui.get_detail()),
        (P::Docked, P::Docked, P::Hidden)
    );
    set_width(&ui, 1732.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector(), ui.get_detail()),
        (P::Docked, P::Docked, P::Docked)
    );
    assert_eq!(ui.get_conversation_width(), 560.);

    // Narrowing the window takes the panels away in the webview order:
    // detail, then inspector, then sidebar.
    set_width(&ui, 1500.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector(), ui.get_detail()),
        (P::Docked, P::Docked, P::Hidden)
    );
    set_width(&ui, 1000.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector(), ui.get_detail()),
        (P::Docked, P::Hidden, P::Hidden)
    );
    set_width(&ui, 700.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector(), ui.get_detail()),
        (P::Hidden, P::Hidden, P::Hidden)
    );
    assert_eq!(ui.get_conversation_width(), 700.);
    // The requests survive: a wide window docks them again.
    set_width(&ui, 1800.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector(), ui.get_detail()),
        (P::Docked, P::Docked, P::Docked)
    );
}

#[test]
fn rules_match_the_host_at_every_boundary() {
    let ui = fixture(1280.);
    let rules = ui.global::<KitPanelRules>();
    for (width, sidebar, inspector, detail) in [
        (831., false, false, false),
        (832., true, false, false),
        (1171., true, false, false),
        (1172., true, true, false),
        (1731., true, true, false),
        (1732., true, true, true),
    ] {
        assert_eq!(
            rules.invoke_sidebar_docks(width, true),
            sidebar,
            "sidebar at {width}"
        );
        assert_eq!(
            rules.invoke_inspector_docks(width, true, true),
            inspector,
            "inspector at {width}"
        );
        assert_eq!(
            rules.invoke_detail_docks(width, true, true, true),
            detail,
            "detail at {width}"
        );
    }
    assert!(rules.invoke_is_phone(599.));
    assert!(!rules.invoke_is_phone(600.));
    // Without the sidebar the inspector keeps the same 560 px reading width.
    assert!(!rules.invoke_inspector_docks(899., false, true));
    assert!(rules.invoke_inspector_docks(900., false, true));
}

#[test]
fn saved_sidebar_width_changes_inspector_threshold_and_sheet() {
    let ui = fixture(1260.);
    ui.set_sidebar_width(360.);
    ui.set_inspector_open(true);
    advance(0);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector()),
        (P::Docked, P::Docked)
    );
    assert_eq!(ui.get_conversation_width(), 560.);
    set_width(&ui, 1259.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector()),
        (P::Docked, P::Hidden)
    );
    assert_eq!(ui.get_conversation_width(), 899.);
    set_width(&ui, 1172.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector()),
        (P::Docked, P::Hidden)
    );
    assert_eq!(ui.get_conversation_width(), 812.);
    set_width(&ui, 920.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector()),
        (P::Docked, P::Hidden)
    );
    assert_eq!(ui.get_conversation_width(), 560.);
    set_width(&ui, 919.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector()),
        (P::Hidden, P::Hidden)
    );
    ui.set_sidebar_open(false);
    advance(0);
    assert_eq!(
        ui.get_inspector(),
        P::Docked,
        "an explicitly closed sidebar claims no width"
    );
    ui.set_sidebar_open(true);
    advance(0);
    set_width(&ui, 920.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector()),
        (P::Docked, P::Hidden)
    );
    set_width(&ui, 1259.);
    assert_eq!(ui.get_inspector(), P::Hidden);
    set_width(&ui, 1172.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    assert_eq!(ui.get_inspector(), P::Sheet);
    assert_eq!(ui.get_sidebar(), P::Docked);
    set_width(&ui, 1260.);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector()),
        (P::Docked, P::Docked)
    );

    let sidebar = fixture(700.);
    sidebar.set_sidebar_width(360.);
    sidebar.invoke_open(KitPane::Sidebar);
    advance(0);
    advance(200);
    assert_eq!(sidebar.get_sidebar(), P::Sheet);
    assert!(sidebar.get_sheet_presented());
    assert_eq!(sidebar.get_sheet_width(), 360.);
    assert_eq!(sidebar.get_sheet_x(), 0.);
    set_width(&sidebar, 920.);
    assert_eq!(sidebar.get_sidebar(), P::Docked);
    assert_eq!(sidebar.get_conversation_width(), 560.);
}

#[test]
fn at_1280_px_the_layout_matches_the_webview() {
    let ui = fixture(1280.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(400);
    assert_eq!(
        (ui.get_sidebar(), ui.get_inspector()),
        (P::Docked, P::Docked)
    );
    assert_eq!(ui.get_conversation_width(), 668.);
    assert_eq!(ui.get_laid_out_conversation(), 668.);
    assert!(!ui.get_sheet_presented());
}

#[test]
fn phone_starts_below_600_px() {
    let ui = fixture(599.);
    assert!(ui.get_phone());
    assert_eq!(ui.get_conversation(), P::Page);
    assert_eq!(ui.get_sidebar(), P::Page);
    set_width(&ui, 600.);
    assert!(!ui.get_phone());
    assert_eq!(ui.get_sidebar(), P::Hidden);
    assert_eq!(ui.get_conversation(), P::Docked);
}

#[test]
fn a_panel_that_does_not_fit_opens_as_a_sheet_at_most_window_minus_48() {
    let ui = fixture(960.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(200);
    assert_eq!(ui.get_inspector(), P::Sheet);
    assert!(ui.get_sheet_presented());
    assert_eq!(ui.get_sheet_width(), 340.);
    assert_eq!(ui.get_sheet_x(), 960. - 340.);
    // The conversation keeps its width under the sheet.
    assert_eq!(ui.get_conversation_width(), 960. - 272.);
    assert_eq!(ui.get_laid_out_conversation(), 960. - 272.);

    // The 560 px detail column is capped at the window width minus 48 px.
    let ui = fixture(600.);
    ui.invoke_open(KitPane::Detail);
    advance(0);
    advance(200);
    assert_eq!(ui.get_detail(), P::Sheet);
    assert_eq!(ui.get_sheet_width(), 552.);
    assert_eq!(ui.get_sheet_rest_x(), 48.);

    // The sidebar slides from the start edge.
    let ui = fixture(700.);
    ui.invoke_open(KitPane::Sidebar);
    advance(0);
    advance(200);
    assert_eq!(ui.get_sidebar(), P::Sheet);
    assert_eq!(ui.get_sheet_width(), 272.);
    assert_eq!(ui.get_sheet_x(), 0.);

    // A sheet whose panel fits after the window grows becomes a docked panel.
    set_width(&ui, 900.);
    assert_eq!(ui.get_sidebar(), P::Docked);
    assert_eq!(ui.get_sheet_pane(), KitPane::Conversation);
}

/// Where the open sheet popup is composited, in window coordinates.
fn popup_origin(ui: &PanelsFixture) -> (f32, f32) {
    let inner = WindowInner::from_pub(ui.window());
    let popups = inner.active_popups();
    assert_eq!(popups.len(), 1, "exactly one sheet is open");
    match &popups[0].location {
        PopupWindowLocation::ChildWindow(at) => (at.x, at.y),
        PopupWindowLocation::TopLevel(_) => panic!("testing backend uses child popups"),
    }
}

#[test]
fn the_sheet_covers_its_own_area_when_the_area_is_offset_or_moves() {
    let ui = fixture(960.);
    ui.set_frame_x(40.);
    ui.set_frame_y(30.);
    advance(0);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(200);
    assert_eq!(popup_origin(&ui), (40., 30.));
    // The covered area moves while the sheet is open: the sheet follows it.
    ui.set_frame_x(60.);
    advance(0);
    advance(20);
    assert_eq!(popup_origin(&ui), (60., 30.));
}

#[test]
fn a_sheet_in_a_conditional_subtree_covers_its_own_area() {
    PLATFORM.with(|_| ());
    let ui = NestedSheetFixture::new().unwrap();
    ui.set_width_in(450.);
    ui.set_open(true);
    ui.show().unwrap();
    advance(0);
    advance(200);
    let inner = WindowInner::from_pub(ui.window());
    let popups = inner.active_popups();
    assert_eq!(popups.len(), 1);
    match &popups[0].location {
        PopupWindowLocation::ChildWindow(at) => assert_eq!((at.x, at.y), (40., 100.)),
        PopupWindowLocation::TopLevel(_) => panic!("testing backend uses child popups"),
    }
}

#[test]
fn escape_closes_the_sheet_and_returns_focus_to_the_opener() {
    let ui = fixture(960.);
    ui.invoke_focus_inspector_opener();
    advance(0);
    assert!(ui.get_opener_focused());
    key(&ui, Key::Return);
    advance(200);
    assert_eq!(ui.get_inspector(), P::Sheet);
    assert!(ui.get_sheet_presented());

    // Keyboard traversal stays inside the sheet.
    key(&ui, Key::Tab);
    key(&ui, Key::Return);
    assert_eq!(ui.get_sheet_child_activations(), 1);
    assert_eq!(ui.get_background_activations(), 0);

    key(&ui, Key::Escape);
    assert_eq!(ui.get_inspector(), P::Hidden);
    assert!(
        ui.get_sheet_presented(),
        "mounted until the closing slide ends"
    );
    advance(90);
    assert!(ui.get_sheet_animating());
    assert_eq!(ui.get_displayed_sheet_pane(), KitPane::Inspector);
    assert_eq!(ui.get_sheet_width(), 340.);
    assert!(ui.get_sheet_x() > 620. && ui.get_sheet_x() < 960.);
    assert_eq!(ui.get_restored(), "", "focus waits until the slide ends");
    advance(200);
    assert!(!ui.get_sheet_presented());
    assert_eq!(ui.get_displayed_sheet_pane(), KitPane::Conversation);
    assert_eq!(ui.get_restored(), "inspector");
    assert!(ui.get_opener_focused());
}

#[test]
fn a_press_on_the_scrim_closes_the_sheet_and_returns_focus() {
    let ui = fixture(720.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(200);
    assert_eq!(ui.get_inspector(), P::Sheet);
    // A press on the sheet itself keeps it open.
    tap(&ui, 720. - 340. + 50., 300.);
    assert_eq!(ui.get_inspector(), P::Sheet);
    // A press on the scrim over the conversation closes it.
    tap(&ui, 100., 300.);
    assert_eq!(ui.get_inspector(), P::Hidden);
    advance(200);
    assert_eq!(ui.get_restored(), "inspector");
    assert!(!ui.get_sheet_presented());
    assert!(ui.get_opener_focused());
    assert_eq!(ui.get_background_activations(), 0);
}

#[test]
fn a_sidebar_sheet_keeps_its_edge_and_can_reverse_before_closing() {
    let ui = fixture(720.);
    ui.invoke_open(KitPane::Sidebar);
    advance(0);
    advance(200);
    tap(&ui, 500., 300.);
    advance(90);
    assert_eq!(ui.get_sheet_pane(), KitPane::Conversation);
    assert_eq!(ui.get_displayed_sheet_pane(), KitPane::Sidebar);
    assert_eq!(ui.get_sheet_width(), 272.);
    assert!(ui.get_sheet_x() < 0. && ui.get_sheet_x() > -272.);
    assert_eq!(ui.get_restored(), "");

    let closing_x = ui.get_sheet_x();
    ui.invoke_toggle(KitPane::Sidebar);
    advance(0);
    assert!((ui.get_sheet_x() - closing_x).abs() < 1.);
    advance(200);
    assert!(ui.get_sheet_presented());
    assert_eq!(ui.get_sheet_x(), 0.);
    assert_eq!(
        ui.get_restored(),
        "",
        "a reversed close must not return focus"
    );
    assert!(!ui.get_sidebar_opener_focused());

    key(&ui, Key::Escape);
    advance(200);
    assert!(!ui.get_sheet_presented());
    assert_eq!(ui.get_displayed_sheet_pane(), KitPane::Conversation);
    assert_eq!(ui.get_restored(), "sidebar");
    assert!(ui.get_sidebar_opener_focused());
}

#[test]
fn phone_pages_stack_above_the_sidebar_and_back_pops_them() {
    let ui = fixture(390.);
    assert_eq!(ui.get_top_page(), KitPane::Conversation);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(300);
    assert_eq!(ui.get_top_page(), KitPane::Inspector);
    assert_eq!(ui.get_inspector(), P::Page);

    // The top page's Back control, inside the 24 px safe area and the 56 px bar.
    tap(&ui, 30., 24. + 28.);
    assert_eq!(ui.get_top_page(), KitPane::Conversation);
    assert_eq!(ui.get_inspector(), P::Hidden);
    assert_eq!(ui.get_restored(), "inspector");
    advance(300);

    // Back from the conversation reaches the sidebar, the stack's first page.
    tap(&ui, 30., 24. + 28.);
    assert_eq!(ui.get_top_page(), KitPane::Sidebar);
    assert_eq!(ui.get_conversation(), P::Hidden);
    advance(300);
    // The sidebar root has no Back: a press there changes nothing.
    tap(&ui, 30., 24. + 28.);
    assert_eq!(ui.get_top_page(), KitPane::Sidebar);
}

#[test]
fn a_sheet_becomes_a_page_on_a_phone_and_back_again() {
    let ui = fixture(720.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(200);
    assert_eq!(ui.get_inspector(), P::Sheet);
    set_width(&ui, 390.);
    assert_eq!(ui.get_inspector(), P::Page);
    assert_eq!(ui.get_top_page(), KitPane::Inspector);
    set_width(&ui, 1280.);
    assert_eq!(ui.get_inspector(), P::Docked);
}

#[test]
fn reduced_motion_removes_sheet_and_dock_travel() {
    // Normal motion: the sheet slides in from its edge and the dock grows.
    let ui = fixture(960.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(90);
    assert!(ui.get_sheet_animating());
    assert!(
        ui.get_sheet_x() > ui.get_sheet_rest_x(),
        "the sheet travels in from the end edge"
    );
    advance(200);
    assert_eq!(ui.get_sheet_x(), ui.get_sheet_rest_x());

    let ui = fixture(1280.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(90);
    assert!(ui.get_inspector_animating());
    assert!(ui.get_inspector_occupied() > 0. && ui.get_inspector_occupied() < 340.);
    advance(200);

    // Reduced motion: the sheet fades in place and the dock lands at once.
    let ui = fixture(960.);
    ui.global::<Theme>().set_reduced_motion(true);
    advance(0);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(60);
    assert!(ui.get_sheet_animating(), "a short fade");
    assert_eq!(ui.get_sheet_x(), ui.get_sheet_rest_x(), "no travel");
    assert!(ui.get_scrim_opacity() > 0. && ui.get_scrim_opacity() < 1.);
    advance(200);

    let ui = fixture(1280.);
    ui.global::<Theme>().set_reduced_motion(true);
    advance(0);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    assert!(!ui.get_inspector_animating());
    assert_eq!(ui.get_inspector_occupied(), 340.);
}

#[test]
fn sheet_scrim_and_back_carry_accessible_roles_and_names() {
    let ui = fixture(960.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(200);
    let roles = |label: &str| -> Vec<AccessibleRole> {
        ElementHandle::find_by_accessible_label(&ui, label)
            .filter_map(|e| e.accessible_role())
            .collect()
    };
    assert!(
        roles("Inspector").contains(&AccessibleRole::Groupbox),
        "the sheet surface"
    );
    assert!(
        roles("Close inspector").contains(&AccessibleRole::Button),
        "the scrim"
    );

    let ui = fixture(390.);
    ui.invoke_open(KitPane::Inspector);
    advance(0);
    advance(300);
    let roles = |label: &str| -> Vec<AccessibleRole> {
        ElementHandle::find_by_accessible_label(&ui, label)
            .filter_map(|e| e.accessible_role())
            .collect()
    };
    assert!(
        roles("Inspector").contains(&AccessibleRole::Groupbox),
        "the page"
    );
    assert!(
        roles("Back").contains(&AccessibleRole::Button),
        "the Back control"
    );
}

#[test]
fn nothing_animates_unless_the_presentation_changed() {
    let ui = fixture(1280.);
    advance(500);
    assert!(!ui.get_inspector_animating());
    assert!(!ui.get_sheet_animating());
    // A width change that keeps every panel's presentation moves nothing.
    set_width(&ui, 1300.);
    ui.set_frame_width(1290.);
    advance(0);
    assert!(!ui.get_inspector_animating());
    assert!(!ui.get_sheet_animating());
}
