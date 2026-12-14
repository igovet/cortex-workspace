//! The shell frame on Slint's testing backend: real pointer and key input, mock time.
//! Window controls, the address history, the panel presentation at the reference
//! sizes, the sidebar width and the connection band.

use super::*;
use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleRole, ElementHandle,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{Color, LogicalPosition, Model, SharedString};
use std::cell::Cell;
use std::time::Duration;
use workspace_client_core::{
    bootstrap::{Event, StartupState},
    model::{ConnectionInfo, ConnectionState},
};
use workspace_slint_ui::KitPanePresentation as P;
use workspace_slint_ui::ShellStartupState;

thread_local! {
    static PLATFORM: () = init_no_event_loop();
}

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn open_with(width: f32, height: f32, storage: ShellStorage) -> Shell {
    PLATFORM.with(|_| ());
    let shell = Shell::new(
        ShellOptions {
            size: Some((width, height)),
            startup: false,
            ..ShellOptions::default()
        },
        storage,
    );
    shell.window().show().unwrap();
    advance(0);
    shell
}

fn open(width: f32, height: f32) -> Shell {
    open_with(width, height, ShellStorage::memory())
}

/// The buttons named `label`, topmost-first is not guaranteed: callers pick by place.
fn buttons(shell: &Shell, label: &str) -> Vec<ElementHandle> {
    ElementHandle::find_by_accessible_label(shell.window(), label)
        .filter(|element| element.accessible_role() == Some(AccessibleRole::Button))
        .collect()
}

/// The one button named `label` in the given vertical band of the window.
fn button_in(shell: &Shell, label: &str, top: f32, bottom: f32) -> ElementHandle {
    let found: Vec<_> = buttons(shell, label)
        .into_iter()
        .filter(|element| {
            let at = element.absolute_position();
            let size = element.size();
            size.width > 0. && size.height > 0. && at.y >= top && at.y + size.height <= bottom
        })
        .collect();
    assert!(
        !found.is_empty(),
        "no {label:?} button between y {top} and {bottom}"
    );
    found.into_iter().next().unwrap()
}

/// A title band button (the band is the window's top 44 px).
fn band_button(shell: &Shell, label: &str) -> ElementHandle {
    button_in(shell, label, 0., 44.)
}

fn click(element: &ElementHandle) {
    element.mock_single_click(PointerEventButton::Left);
    advance(0);
}

fn key(shell: &Shell, text: impl Into<SharedString>) {
    let text = text.into();
    shell
        .window()
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    shell
        .window()
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    advance(0);
}

fn pointer(shell: &Shell, event: WindowEvent) {
    shell.window().window().dispatch_event(event);
}

fn settle() {
    advance(0);
    advance(500);
}

#[test]
fn the_frame_starts_in_place_with_the_webview_band_geometry() {
    let shell = open(1280., 800.);
    let w = shell.window();
    // The window's first size is no resize: the sidebar is docked at once, not sliding in.
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    assert_eq!(w.get_laid_out_sidebar(), 272.);
    assert_eq!(w.get_laid_out_conversation(), 1280. - 272.);
    let at = |element: &ElementHandle| {
        let position = element.absolute_position();
        let size = element.size();
        (position.x, position.y, size.width, size.height)
    };
    // `.titlebar .tb-toggle`: 30 px, 6 px in; `.titlebar .tb-main` 6 px after the 272 px
    // sidebar part, no gap; 28 px `.ib`.
    assert_eq!(at(&band_button(&shell, "Sidebar")), (6., 7., 30., 30.));
    assert_eq!(at(&band_button(&shell, "Back")), (278., 8., 28., 28.));
    assert_eq!(at(&band_button(&shell, "Forward")), (306., 8., 28., 28.));
    // `.titlebar .win button`: 28 x 28 px, 6 px from the end edge.
    assert_eq!(
        at(&band_button(&shell, "Close window")),
        (1280. - 6. - 28., 8., 28., 28.)
    );
    assert_eq!(
        at(&band_button(&shell, "Minimize")),
        (1280. - 6. - 3. * 28., 8., 28., 28.)
    );
    // `.titlebar .win` sits 4 px after the Inspector toggle.
    assert_eq!(
        at(&band_button(&shell, "Inspector")),
        (1280. - 6. - 3. * 28. - 4. - 28., 8., 28., 28.)
    );
    // `.sb-head`: New task takes the line inside the sidebar's 8 px padding, then the
    // 32 px Search and Settings, 2 px apart.
    assert_eq!(
        at(&button_in(&shell, "New task", 44., 800.)),
        (8., 52., 188., 32.)
    );
    assert_eq!(
        at(&button_in(&shell, "Search", 44., 800.)),
        (198., 52., 32., 32.)
    );
    assert_eq!(
        at(&button_in(&shell, "Settings", 44., 800.)),
        (232., 52., 32., 32.)
    );
    // `.sb-nav`: four equal 42 px places, 2 px apart, 6 px below the head.
    let place = |label: &str| at(&button_in(&shell, label, 44., 800.));
    assert_eq!(place("Inbox"), (8., 90., 62.5, 42.));
    assert_eq!(place("Home"), (72.5, 90., 62.5, 42.));
    assert_eq!(place("Board"), (137., 90., 62.5, 42.));
    assert_eq!(place("Archive"), (201.5, 90., 62.5, 42.));
    // `.sb-view-head`: 4 px below, 36 px with its rule and 2 px 8 px padding: the switch
    // takes the room before the 28 px Sort projects and Add project, centred.
    assert_eq!(place("Add project"), (272. - 8. - 28., 139.5, 28., 28.));
    assert_eq!(
        place("Sort projects"),
        (272. - 8. - 28. - 2. - 28., 139.5, 28., 28.)
    );
}

/// The sidebar's foot (`.sidebar-e .sb-foot`) is one 36 px line anchored at the column's
/// bottom with Help 4 px above the bottom at its start; Add project, Search, Sort
/// projects and Help are off with their reasons, and Settings (in the head) opens the
/// settings.
#[test]
fn the_sidebar_foot_is_anchored_and_offers_only_what_the_native_app_can_do() {
    for height in [540., 800., 1080.] {
        let shell = open(1280., height);
        let help = button_in(&shell, "Help and shortcuts", height - 36., height);
        assert_eq!(
            (
                help.absolute_position().x,
                help.absolute_position().y,
                help.size().width
            ),
            (0., height - 4. - 28., 28.)
        );
        let add = button_in(&shell, "Add project", 44., 200.);
        let settings = button_in(&shell, "Settings", 44., 100.);
        for off in [&add, &help] {
            assert_eq!(off.accessible_enabled(), Some(false));
            assert!(
                off.accessible_description()
                    .is_some_and(|d| d.contains("not")),
                "says why"
            );
        }
        let search = button_in(&shell, "Search", 44., height);
        assert_eq!(search.accessible_enabled(), Some(false));
        assert_eq!(
            search.accessible_description().as_deref(),
            Some(view::SEARCH_OFF)
        );
        click(&settings);
        assert_eq!(shell.href(), "/settings/app/appearance");
    }
}

#[derive(Default)]
struct Recorder {
    minimized: Cell<u32>,
    maximized: Cell<bool>,
    closed: Cell<u32>,
    drags: Cell<u32>,
}

impl WindowOps for Recorder {
    fn minimize(&self, _: &ShellWindow) {
        self.minimized.set(self.minimized.get() + 1);
    }
    fn toggle_maximize(&self, _: &ShellWindow) -> bool {
        self.maximized.set(!self.maximized.get());
        self.maximized.get()
    }
    fn close(&self, _: &ShellWindow) {
        self.closed.set(self.closed.get() + 1);
    }
    fn drag(&self, _: &ShellWindow) {
        self.drags.set(self.drags.get() + 1);
    }
}

#[test]
fn window_controls_minimize_maximize_restore_and_close() {
    let shell = open(1280., 800.);
    let ops = Rc::new(Recorder::default());
    shell.set_window_ops(ops.clone());
    assert!(shell.window().get_frameless());

    click(&band_button(&shell, "Minimize"));
    assert_eq!(ops.minimized.get(), 1);
    click(&band_button(&shell, "Maximize"));
    assert!(ops.maximized.get() && shell.window().get_window_maximized());
    assert!(
        buttons(&shell, "Maximize").is_empty(),
        "the control now says Restore"
    );
    click(&band_button(&shell, "Restore"));
    assert!(!ops.maximized.get() && !shell.window().get_window_maximized());
    click(&band_button(&shell, "Close window"));
    assert_eq!(ops.closed.get(), 1);
}

#[test]
fn the_free_band_moves_after_3_px_and_maximizes_on_a_double_click() {
    let shell = open(1280., 800.);
    let ops = Rc::new(Recorder::default());
    shell.set_window_ops(ops.clone());
    let button = PointerEventButton::Left;
    // A free part of the band: after the place, before the next action.
    let at = LogicalPosition::new(700., 22.);
    pointer(&shell, WindowEvent::PointerMoved { position: at });
    pointer(
        &shell,
        WindowEvent::PointerPressed {
            position: at,
            button,
        },
    );
    pointer(
        &shell,
        WindowEvent::PointerMoved {
            position: LogicalPosition::new(702., 22.),
        },
    );
    assert_eq!(ops.drags.get(), 0, "2 px is not yet a drag");
    pointer(
        &shell,
        WindowEvent::PointerMoved {
            position: LogicalPosition::new(703., 22.),
        },
    );
    assert_eq!(ops.drags.get(), 1);
    pointer(
        &shell,
        WindowEvent::PointerMoved {
            position: LogicalPosition::new(720., 22.),
        },
    );
    assert_eq!(ops.drags.get(), 1, "one move request per press");
    pointer(
        &shell,
        WindowEvent::PointerReleased {
            position: LogicalPosition::new(720., 22.),
            button,
        },
    );
    advance(500);

    for _ in 0..2 {
        pointer(
            &shell,
            WindowEvent::PointerPressed {
                position: at,
                button,
            },
        );
        advance(20);
        pointer(
            &shell,
            WindowEvent::PointerReleased {
                position: at,
                button,
            },
        );
        advance(20);
    }
    assert!(
        ops.maximized.get(),
        "a double click on the free band maximizes"
    );
    assert!(shell.window().get_window_maximized());
    assert_eq!(ops.drags.get(), 1);

    // A press on a control is the control's: the sidebar toggle does not move the window.
    let toggle = band_button(&shell, "Sidebar");
    let centre = toggle.absolute_position();
    let size = toggle.size();
    let on = LogicalPosition::new(centre.x + size.width / 2., centre.y + size.height / 2.);
    pointer(
        &shell,
        WindowEvent::PointerPressed {
            position: on,
            button,
        },
    );
    pointer(
        &shell,
        WindowEvent::PointerMoved {
            position: LogicalPosition::new(on.x + 10., on.y),
        },
    );
    pointer(
        &shell,
        WindowEvent::PointerReleased {
            position: LogicalPosition::new(on.x + 10., on.y),
            button,
        },
    );
    assert_eq!(ops.drags.get(), 1);
}

#[test]
fn a_framed_window_leaves_moves_and_maximize_to_its_frame() {
    PLATFORM.with(|_| ());
    let shell = Shell::new(
        ShellOptions {
            frameless: false,
            size: Some((1280., 800.)),
            startup: false,
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    shell.window().show().unwrap();
    let ops = Rc::new(Recorder::default());
    shell.set_window_ops(ops.clone());
    assert!(
        buttons(&shell, "Close window").is_empty(),
        "no window controls of its own"
    );
    let at = LogicalPosition::new(700., 22.);
    let button = PointerEventButton::Left;
    pointer(
        &shell,
        WindowEvent::PointerPressed {
            position: at,
            button,
        },
    );
    pointer(
        &shell,
        WindowEvent::PointerMoved {
            position: LogicalPosition::new(720., 22.),
        },
    );
    pointer(
        &shell,
        WindowEvent::PointerReleased {
            position: at,
            button,
        },
    );
    assert_eq!(ops.drags.get(), 0);
}

#[test]
fn back_forward_not_found_and_back_to_home() {
    let shell = open(1280., 800.);
    let w = shell.window();
    assert_eq!(w.get_address(), "/m/local");
    assert_eq!(w.get_page(), ShellPage::Home);
    assert!(!w.get_can_go_back() && !w.get_can_go_forward());

    click(&button_in(&shell, "Inbox", 44., 800.));
    assert_eq!(w.get_address(), "/m/local/inbox");
    assert_eq!(w.get_crumb(), "Inbox");
    assert_eq!(w.get_page(), ShellPage::Placeholder);
    assert!(w.get_can_go_back());

    click(&band_button(&shell, "Back"));
    assert_eq!(w.get_address(), "/m/local");
    assert!(w.get_can_go_forward());
    click(&band_button(&shell, "Forward"));
    assert_eq!(w.get_address(), "/m/local/inbox");
    assert!(!w.get_can_go_forward());

    shell.open_href("/no/such/place");
    assert_eq!(w.get_page(), ShellPage::NotFound);
    assert_eq!(w.get_page_message(), "This page does not exist");
    assert_eq!(w.get_crumb(), "Not found");
    click(&button_in(&shell, "Back to Home", 44., 800.));
    assert_eq!(w.get_address(), "/m/local");
    assert_eq!(w.get_page(), ShellPage::Home);
    click(&band_button(&shell, "Back"));
    assert_eq!(
        w.get_address(),
        "/no/such/place",
        "Back returns to the address that was not found"
    );
}

#[test]
fn the_next_action_opens_a_new_task_and_leaves_the_band_there() {
    let shell = open(1280., 800.);
    let w = shell.window();
    assert_eq!(w.get_next_action_label(), "New task");
    click(&band_button(&shell, "New task"));
    assert_eq!(w.get_address(), "/m/local/new");
    assert_eq!(w.get_next_action_label(), "");
    assert!(
        buttons(&shell, "New task")
            .iter()
            .all(|element| element.absolute_position().y >= 44.),
        "only the sidebar row is left"
    );
}

#[test]
fn at_960_by_540_a_requested_inspector_is_a_sheet_beside_the_docked_sidebar() {
    let shell = open(960., 540.);
    let w = shell.window();
    w.global::<workspace_slint_ui::Theme>()
        .set_reduced_motion(true);
    click(&band_button(&shell, "Inspector"));
    settle();
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    assert_eq!(w.get_inspector_presentation(), P::Sheet);
    assert!(w.get_sheet_presented());
    assert_eq!(w.get_sheet_width(), 340.);
    assert_eq!(w.get_laid_out_conversation(), 960. - 272.);
    // The sheet names itself and its scrim.
    assert!(
        ElementHandle::find_by_accessible_label(w, "Close inspector")
            .any(|element| element.accessible_role() == Some(AccessibleRole::Button))
    );

    key(&shell, Key::Escape);
    assert_eq!(w.get_inspector_presentation(), P::Hidden);
    settle();
    assert!(!w.get_sheet_presented());
    assert!(
        w.get_inspector_toggle_focused(),
        "focus returns to the opener"
    );
}

#[test]
fn at_1280_by_800_sidebar_and_inspector_dock_with_a_668_px_conversation() {
    let shell = open(1280., 800.);
    let w = shell.window();
    click(&band_button(&shell, "Inspector"));
    settle();
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    assert_eq!(w.get_inspector_presentation(), P::Docked);
    assert_eq!(w.get_conversation_width(), 668.);
    assert_eq!(w.get_laid_out_conversation(), 668.);
    assert_eq!(w.get_laid_out_sidebar(), 272.);
    assert_eq!(w.get_laid_out_inspector(), 340.);
    assert_eq!(w.get_title_band_sidebar_width(), 272.);
    assert!(!w.get_sheet_presented());
    // Pointer layout: the webview's 28 px icon buttons.
    assert_eq!(band_button(&shell, "Inspector").size().height, 28.);
    // Toggling again closes the docked inspector.
    click(&band_button(&shell, "Inspector"));
    settle();
    assert_eq!(w.get_inspector_presentation(), P::Hidden);
    assert_eq!(w.get_laid_out_conversation(), 1280. - 272.);
}

#[test]
fn at_1920_by_1080_sidebar_inspector_and_work_panel_dock() {
    let shell = open(1920., 1080.);
    let w = shell.window();
    // `inspectorVisible` (prefs.ts): with no choice yet, a window of 1440 px or more
    // shows the Inspector beside a page that is not a task's.
    settle();
    assert_eq!(w.get_inspector_presentation(), P::Docked);
    assert!(!w.get_inspector_chosen());
    // The machine section's `.kv` rows: 18 px lines 4 px apart, a 22 px pitch.
    let row_y = |name: &str| {
        ElementHandle::find_by_accessible_label(w, name)
            .find(|e| e.accessible_role() == Some(AccessibleRole::Text) && e.size().width > 0.)
            .unwrap_or_else(|| panic!("no Inspector row {name:?}"))
            .absolute_position()
            .y
    };
    assert_eq!(row_y("Connection") - row_y("Kind"), 22.);
    assert_eq!(row_y("Projects") - row_y("Connection"), 22.);
    // The band offers the work panel's toggle on a task only (TaskWorkToggle).
    assert!(buttons(&shell, "Work panel").is_empty());
    shell.open_pane(KitPane::Detail);
    settle();
    assert_eq!(
        (
            w.get_sidebar_presentation(),
            w.get_inspector_presentation(),
            w.get_detail_presentation()
        ),
        (P::Docked, P::Docked, P::Docked)
    );
    assert_eq!(w.get_conversation_width(), 1920. - 272. - 340. - 560.);
    assert_eq!(w.get_laid_out_conversation(), 1920. - 272. - 340. - 560.);
    assert_eq!(w.get_laid_out_detail(), 560.);
}

/// The owner's first press on the Inspector's toggle is the choice
/// (`cw.ws.inspectorHidden`): it is kept, and a later window starts with it instead
/// of the width default; a task's page never shows the default Inspector.
#[test]
fn the_inspector_choice_overrides_the_wide_default_and_is_remembered() {
    let shell = open(1920., 1080.);
    let w = shell.window();
    settle();
    assert!(w.get_inspector_open());
    click(&band_button(&shell, "Inspector"));
    settle();
    assert!(w.get_inspector_chosen() && !w.get_inspector_open());
    assert_eq!(w.get_inspector_presentation(), P::Hidden);
    assert_eq!(
        shell.state.borrow().prefs.get(INSPECTOR_HIDDEN_KEY),
        serde_json::json!(true)
    );
    let mut prefs = MemoryStorage::default();
    prefs.set(INSPECTOR_HIDDEN_KEY, "true").unwrap();
    let again = open_with(
        1920.,
        1080.,
        ShellStorage {
            state: Box::new(MemoryStorage::default()),
            prefs: Box::new(prefs),
        },
    );
    settle();
    assert!(again.window().get_inspector_chosen());
    assert_eq!(again.window().get_inspector_presentation(), P::Hidden);
    // Below 1440 px the default is closed.
    let narrow = open(1280., 800.);
    settle();
    assert_eq!(narrow.window().get_inspector_presentation(), P::Hidden);
}

#[test]
fn at_390_by_844_panes_are_stack_pages_with_back() {
    let shell = open(390., 844.);
    let w = shell.window();
    assert!(w.get_phone() && w.get_touch_layout());
    assert_eq!(w.get_top_page(), KitPane::Conversation);
    assert_eq!(w.get_sidebar_presentation(), P::Page);
    // The frameless phone frame has one 56 px title band (PhoneBar): no window controls
    // and no tab strip. Its Details opens the Inspector page.
    for label in ["Minimize", "Close window", "New tab"] {
        assert!(
            buttons(&shell, label)
                .iter()
                .all(|b| b.size().width == 0. || b.size().height == 0.),
            "no {label} on the phone"
        );
    }
    let details = button_in(&shell, "Details", 0., 56.);
    assert_eq!(
        details.size().height,
        44.,
        "touch layout: 44 px icon buttons"
    );
    click(&details);
    settle();
    assert_eq!(w.get_top_page(), KitPane::Inspector);
    assert_eq!(w.get_inspector_presentation(), P::Page);

    // The Inspector page's bar Back pops it (approved stack, deviation 9).
    let back = button_in(&shell, "Back", 0., 56.);
    click(&back);
    settle();
    assert_eq!(w.get_top_page(), KitPane::Conversation);
    assert_eq!(w.get_inspector_presentation(), P::Hidden);
    // Menu goes back to the stack's first page, the sidebar.
    click(&button_in(&shell, "Menu", 0., 56.));
    settle();
    assert_eq!(
        w.get_top_page(),
        KitPane::Sidebar,
        "the sidebar is the first page"
    );

    // A destination on the sidebar page opens its page.
    click(&button_in(&shell, "Board", 56., 844.));
    settle();
    assert_eq!(w.get_address(), "/m/local/board");
    assert_eq!(w.get_top_page(), KitPane::Conversation);
}

#[test]
fn the_sidebar_width_is_remembered_and_the_grip_persists_it() {
    let mut prefs = MemoryStorage::default();
    prefs.set(SIDEBAR_WIDTH_KEY, "300").unwrap();
    let storage = ShellStorage {
        state: Box::new(MemoryStorage::default()),
        prefs: Box::new(prefs),
    };
    let shell = open_with(1280., 800., storage);
    let w = shell.window();
    settle();
    assert_eq!(w.get_sidebar_width(), 300.);
    assert_eq!(w.get_laid_out_sidebar(), 300.);
    assert_eq!(w.get_title_band_sidebar_width(), 300.);

    w.invoke_focus_grip();
    key(&shell, Key::RightArrow);
    assert_eq!(w.get_sidebar_width(), 316.);
    assert_eq!(shell.stored_sidebar_width(), 316.);
    key(&shell, Key::End);
    assert_eq!(w.get_sidebar_width(), 360.);
    assert_eq!(shell.stored_sidebar_width(), 360.);
    key(&shell, Key::Home);
    assert_eq!(w.get_sidebar_width(), 220.);
    assert_eq!(shell.stored_sidebar_width(), 220.);
    let grip = ElementHandle::find_by_accessible_label(w, "Sidebar width")
        .next()
        .unwrap();
    assert_eq!(grip.accessible_role(), Some(AccessibleRole::Slider));
    assert_eq!(grip.accessible_value_minimum(), Some(220.));
    assert_eq!(grip.accessible_value_maximum(), Some(360.));

    // An invalid stored width falls back to the 272 px default.
    let mut prefs = MemoryStorage::default();
    prefs.set(SIDEBAR_WIDTH_KEY, "500").unwrap();
    let shell = open_with(
        1280.,
        800.,
        ShellStorage {
            state: Box::new(MemoryStorage::default()),
            prefs: Box::new(prefs),
        },
    );
    assert_eq!(shell.window().get_sidebar_width(), 272.);
}

#[test]
fn a_saved_360_px_sidebar_moves_the_inspector_threshold_to_1260_px() {
    let mut prefs = MemoryStorage::default();
    prefs.set(SIDEBAR_WIDTH_KEY, "360").unwrap();
    let shell = open_with(
        1172.,
        800.,
        ShellStorage {
            state: Box::new(MemoryStorage::default()),
            prefs: Box::new(prefs),
        },
    );
    let w = shell.window();
    w.global::<workspace_slint_ui::Theme>()
        .set_reduced_motion(true);
    click(&band_button(&shell, "Inspector"));
    settle();
    assert_eq!(w.get_inspector_presentation(), P::Sheet);
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    assert_eq!(w.get_laid_out_sidebar(), 360.);
    w.window().set_size(LogicalSize::new(1260., 800.));
    settle();
    assert_eq!(w.get_inspector_presentation(), P::Docked);
    assert_eq!(w.get_laid_out_conversation(), 560.);
}

#[test]
fn the_window_background_is_the_theme_canvas_before_it_is_shown() {
    PLATFORM.with(|_| ());
    let dark = Shell::new(ShellOptions::default(), ShellStorage::memory());
    assert_eq!(
        dark.window().get_painted_background().color(),
        Color::from_rgb_u8(0x1b, 0x1a, 0x18)
    );
    let light = Shell::new(
        ShellOptions {
            dark: false,
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    assert_eq!(
        light.window().get_painted_background().color(),
        Color::from_rgb_u8(0xf8, 0xf7, 0xf3)
    );
}

fn connection(state: ConnectionState) -> Option<StartupState> {
    Some(StartupState::Connection(ConnectionInfo {
        state,
        reason: None,
        path: None,
    }))
}

#[test]
fn the_connection_band_follows_the_client_state_and_retries() {
    let shell = open(1280., 800.);
    let w = shell.window();
    let retries = Rc::new(Cell::new(0));
    {
        let retries = retries.clone();
        shell.on_retry(move || retries.set(retries.get() + 1));
    }
    assert_eq!(
        w.get_band(),
        ShellBand::None,
        "nothing before the first state"
    );
    shell.set_machine(MachineView {
        state: connection(ConnectionState::Disconnected),
        ..MachineView::default()
    });
    advance(0);
    assert_eq!(w.get_band(), ShellBand::Lost);
    assert_eq!(w.get_band_text(), view::DISCONNECTED);
    assert!(!w.get_connected());
    click(&button_in(&shell, "Retry", 44., 800.));
    assert_eq!(retries.get(), 1);

    shell.set_machine(MachineView {
        state: connection(ConnectionState::Connected),
        projects: 2,
        ..MachineView::default()
    });
    advance(0);
    assert_eq!(w.get_band(), ShellBand::None);
    assert!(w.get_connected());
    let facts: Vec<_> = w
        .get_facts()
        .iter()
        .map(|fact| fact.text.to_string())
        .collect();
    assert_eq!(facts, ["2 projects"]);
    let kv: Vec<_> = w
        .get_machine_facts()
        .iter()
        .map(|row| (row.name.to_string(), row.value.to_string()))
        .collect();
    assert_eq!(kv[2], ("Connection".to_string(), "Connected".to_string()));
    assert_eq!(kv[3], ("Projects".to_string(), "2".to_string()));
}

#[test]
fn offline_retry_keeps_the_connection_band_until_reconnected() {
    let shell = seeded(1280., 800.);
    let retries = Rc::new(Cell::new(0));
    let count = retries.clone();
    shell.on_retry(move || count.set(count.get() + 1));
    shell.accept(&Event::State(StartupState::Connection(ConnectionInfo {
        state: ConnectionState::Disconnected,
        reason: None,
        path: None,
    })));
    advance(0);
    assert_eq!(shell.window().get_band(), ShellBand::Lost);
    click(&button_in(&shell, "Retry", 44., 800.));
    assert_eq!(retries.get(), 1);
    // Bootstrap emits this when Refresh is submitted while disconnected.
    shell.accept(&Event::RequestFailed(
        workspace_client_core::client::ClientError::Disconnected,
    ));
    advance(0);
    assert_eq!(shell.window().get_band(), ShellBand::Lost);
    assert_eq!(shell.window().get_band_text(), view::DISCONNECTED);
    assert!(shell.window().get_framed());
    shell.accept(&Event::State(StartupState::Connection(ConnectionInfo {
        state: ConnectionState::Connected,
        reason: None,
        path: None,
    })));
    shell.accept(&Event::MachineReadsStarted {
        new_connection: true,
    });
    shell.accept(&Event::MachineReadsFinished {
        registry_read: true,
    });
    advance(0);
    assert_eq!(shell.window().get_band(), ShellBand::None);
}

#[test]
fn shell_controls_carry_accessible_roles_and_names() {
    let shell = open(1280., 800.);
    for label in [
        "Sidebar",
        "Back",
        "Forward",
        "New task",
        "Search",
        "Settings",
        "Sort projects",
        "Add project",
        "Inspector",
        "Minimize",
        "Maximize",
        "Close window",
        "Home",
        "Inbox",
        "Board",
        "Archive",
    ] {
        assert!(
            !buttons(&shell, label).is_empty(),
            "{label} is a named button"
        );
    }
    let home = button_in(&shell, "Home", 44., 800.);
    assert_eq!(
        home.accessible_description().as_deref(),
        Some("Current page")
    );
    assert!(
        ElementHandle::find_by_accessible_label(shell.window(), "Workspace")
            .any(|element| element.accessible_role() == Some(AccessibleRole::Groupbox))
    );
}

// ---- Startup, sidebar content, workspace tabs (seeded client state) ----

fn seeded_with(width: f32, height: f32, seed: &seed::Seed, storage: ShellStorage) -> Shell {
    let shell = open_with(width, height, storage);
    for event in seed.events() {
        shell.accept(&event);
    }
    advance(0);
    shell
}

fn seeded(width: f32, height: f32) -> Shell {
    seeded_with(width, height, &seed::demo(), ShellStorage::memory())
}

/// The one element named `label` with `role` that is laid out on screen.
fn element(shell: &Shell, label: &str, role: AccessibleRole) -> ElementHandle {
    let found: Vec<_> = ElementHandle::find_by_accessible_label(shell.window(), label)
        .filter(|element| element.accessible_role() == Some(role))
        .filter(|element| element.size().width > 0. && element.size().height > 0.)
        .collect();
    assert!(!found.is_empty(), "no {role:?} named {label:?}");
    found.into_iter().next().unwrap()
}

fn row(shell: &Shell, label: &str) -> ElementHandle {
    element(shell, label, AccessibleRole::Button)
}

fn tab_titles(shell: &Shell) -> Vec<String> {
    shell
        .window()
        .get_tabs()
        .iter()
        .map(|tab| tab.title.to_string())
        .collect()
}

#[test]
fn the_startup_screen_stands_until_the_machine_is_read() {
    PLATFORM.with(|_| ());
    let shell = Shell::new(
        ShellOptions {
            size: Some((1280., 800.)),
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    shell.window().show().unwrap();
    advance(0);
    let w = shell.window();
    assert!(
        !w.get_framed(),
        "nothing of the frame before the first read"
    );
    assert_eq!(w.get_startup_line(), "");
    assert!(
        buttons(&shell, "Close window")
            .iter()
            .any(|b| b.size().width > 0.),
        "own window controls"
    );
    advance(startup::SLOW_MS);
    assert_eq!(w.get_startup_line(), startup::LOADING);
    advance(startup::LONG_MS - startup::SLOW_MS);
    assert_eq!(w.get_startup_line(), startup::STILL_WAITING);
    for event in seed::demo().events() {
        shell.accept(&event);
    }
    advance(0);
    assert!(w.get_framed(), "the frame is built after the machine reads");
    assert_eq!(w.get_page(), ShellPage::Home);
}

#[test]
fn a_failed_first_read_offers_try_again_and_an_unreachable_service_builds_the_offline_frame() {
    PLATFORM.with(|_| ());
    let shell = Shell::new(
        ShellOptions {
            size: Some((1280., 800.)),
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    shell.window().show().unwrap();
    let retries = Rc::new(Cell::new(0));
    {
        let retries = retries.clone();
        shell.on_retry(move || retries.set(retries.get() + 1));
    }
    shell.accept(&Event::State(StartupState::Connection(ConnectionInfo {
        state: ConnectionState::Connected,
        reason: None,
        path: None,
    })));
    shell.accept(&Event::RequestFailed(
        workspace_client_core::client::ClientError::Refused {
            code: "busy".into(),
            message: "The project store is busy.".into(),
        },
    ));
    shell.accept(&Event::MachineReadsFinished {
        registry_read: false,
    });
    advance(0);
    let w = shell.window();
    assert!(!w.get_framed());
    assert_eq!(w.get_startup_state(), ShellStartupState::Failed);
    assert_eq!(w.get_startup_reason(), "The project store is busy.");
    click(&row(&shell, "Try again"));
    assert_eq!(retries.get(), 1);

    shell.accept(&Event::MachineReadsStarted {
        new_connection: false,
    });
    shell.accept(&Event::MachineReadsFinished {
        registry_read: true,
    });
    advance(0);
    assert!(w.get_framed());
    assert_eq!(
        w.get_page(),
        ShellPage::NoProjects,
        "a successful empty registry is a first-run view"
    );

    let shell = Shell::new(ShellOptions::default(), ShellStorage::memory());
    let w = shell.window();
    assert!(!w.get_framed());
    shell.accept(&Event::State(StartupState::Connection(ConnectionInfo {
        state: ConnectionState::Disconnected,
        reason: None,
        path: None,
    })));
    advance(0);
    assert!(
        w.get_framed(),
        "an unreachable service is the offline workspace"
    );
    assert_eq!(w.get_band(), ShellBand::Lost);
}

#[test]
fn seeded_data_fills_the_title_band_facts_and_destination_counts() {
    let shell = seeded(1280., 800.);
    let w = shell.window();
    let facts: Vec<_> = w
        .get_facts()
        .iter()
        .map(|fact| fact.text.to_string())
        .collect();
    assert_eq!(facts, ["2 projects", "2 working", "2 need you"]);
    assert!(w.get_facts().row_data(2).unwrap().warn);
    let counts: Vec<_> = w
        .get_nav_items()
        .iter()
        .map(|item| (item.id.to_string(), item.count.to_string()))
        .collect();
    assert_eq!(counts[1], ("inbox".to_string(), "2".to_string()));
    assert_eq!(counts[2], ("search".to_string(), String::new()));
    assert_eq!(counts[5], ("archive".to_string(), String::new()));
    assert_eq!(w.get_next_action_label(), "New task");
    assert_eq!(w.get_machine_facts().row_data(3).unwrap().value, "2");
}

/// Opens the seeded demo, then takes the machine offline (the harness's offline-stale state).
fn offline_at(width: f32, height: f32) -> Shell {
    let shell = seeded(width, height);
    for event in seed::demo().offline() {
        shell.accept(&event);
    }
    advance(0);
    assert_eq!(shell.window().get_band(), ShellBand::Lost);
    shell
}

/// The laid-out element named `label` with `role` whose top lies in the window's top `band` px.
fn in_band(shell: &Shell, label: &str, role: AccessibleRole, band: f32) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(shell.window(), label).find(|element| {
        let at = element.absolute_position();
        let size = element.size();
        element.accessible_role() == Some(role)
            && size.width > 0.
            && size.height > 0.
            && at.y < band
    })
}

/// The control's horizontal extent; it must lie fully inside `[0, width]`.
fn inside(element: &ElementHandle, label: &str, width: f32) -> (f32, f32) {
    let start = element.absolute_position().x;
    let end = start + element.size().width;
    assert!(
        start >= 0. && end <= width,
        "{label} at {start}..{end} is outside the {width} px window"
    );
    (start, end)
}

#[test]
fn the_window_controls_stay_inside_the_window_with_the_offline_facts() {
    for (width, height) in [(960., 540.), (600., 540.), (360., 640.)] {
        let shell = offline_at(width, height);
        let w = shell.window();
        assert_eq!(w.get_crumb(), "Home");
        // The phone frame has no window controls (phone.css).
        if w.get_phone() {
            for label in ["Minimize", "Maximize", "Close window"] {
                assert!(
                    in_band(&shell, label, AccessibleRole::Button, 844.).is_none(),
                    "no {label} on the phone"
                );
            }
            continue;
        }
        let controls: Vec<_> = ["Minimize", "Maximize", "Close window"]
            .into_iter()
            .map(|label| {
                let control = in_band(&shell, label, AccessibleRole::Button, 44.)
                    .unwrap_or_else(|| panic!("no {label} control at {width}x{height}"));
                assert_eq!(
                    control.size().width,
                    28.,
                    "{label} keeps its 28 px at {width}x{height}"
                );
                inside(&control, label, width)
            })
            .collect();
        // 6 px from the end edge (`.titlebar .tb-main`), side by side.
        assert_eq!(
            controls[2].1,
            width - 6.,
            "Close ends 6 px from the window's end edge at {width}x{height}"
        );
        assert_eq!(controls[0].1, controls[1].0);
        assert_eq!(controls[1].1, controls[2].0);
        // The rest of the band keeps its order before the controls, none cut.
        let mut previous = 0.;
        for label in ["Back", "Forward", "New task", "Inspector"] {
            let control = in_band(&shell, label, AccessibleRole::Button, 44.)
                .unwrap_or_else(|| panic!("no {label} control at {width}x{height}"));
            let (start, end) = inside(&control, label, width);
            assert!(
                start >= previous,
                "{label} at {start} overlaps the control before it"
            );
            previous = end;
        }
        assert!(
            previous <= controls[0].0,
            "the panel toggles stay before Minimize"
        );
    }
}

#[test]
fn the_title_band_facts_give_way_whole_with_the_count_of_what_needs_you_last() {
    let fact = |shell: &Shell, text: &str| in_band(shell, text, AccessibleRole::Text, 44.);
    // 1920 px: the place and every fact, whole.
    let shell = offline_at(1920., 1080.);
    for text in [
        "2 projects",
        "2 working last known",
        "2 need you last known",
    ] {
        assert!(fact(&shell, text).is_some(), "{text} shows at 1920 px");
    }
    // 960 x 540: the leading facts give way first; what is shown is never cut.
    let shell = offline_at(960., 540.);
    assert!(
        fact(&shell, "2 projects").is_none(),
        "the project count gives way first"
    );
    let needs = fact(&shell, "2 need you last known").expect("the count of what needs you stays");
    let place = in_band(&shell, "Place: Home", AccessibleRole::Text, 44.).expect("the place");
    let new_task = in_band(&shell, "New task", AccessibleRole::Button, 44.).expect("New task");
    let place_end = place.absolute_position().x + place.size().width;
    let needs_start = needs.absolute_position().x;
    assert!(needs_start >= place_end, "the fact starts after the place");
    assert!(
        needs_start + needs.size().width <= new_task.absolute_position().x,
        "the fact ends before the next action"
    );
}

#[test]
fn a_long_place_name_shortens_and_leaves_the_window_controls_whole() {
    let name =
        "Rework the connection recovery so a long task name never pushes the window controls out";
    for (width, height) in [(960., 540.), (600., 540.)] {
        let shell = offline_at(width, height);
        let w = shell.window();
        w.set_crumb(name.into());
        advance(0);
        for label in ["Minimize", "Maximize", "Close window"] {
            let control = in_band(&shell, label, AccessibleRole::Button, 44.)
                .unwrap_or_else(|| panic!("no {label} control at {width}x{height}"));
            assert_eq!(
                control.size().width,
                28.,
                "{label} keeps its 28 px at {width}x{height}"
            );
            inside(&control, label, width);
        }
        let place = in_band(&shell, &format!("Place: {name}"), AccessibleRole::Text, 44.)
            .unwrap_or_else(|| panic!("the place at {width}x{height}"));
        let new_task = in_band(&shell, "New task", AccessibleRole::Button, 44.).expect("New task");
        let place_end = place.absolute_position().x + place.size().width;
        assert!(
            place.size().width >= 64.,
            "the place keeps at least 64 px at {width}x{height}"
        );
        assert!(
            place_end <= new_task.absolute_position().x,
            "the place shortens before the next action"
        );
    }
}

#[test]
fn the_sidebar_list_starts_right_under_the_destinations_at_every_height() {
    let mut tops = Vec::new();
    for (width, height) in [(1280., 800.), (960., 540.), (1920., 1080.)] {
        let shell = seeded(width, height);
        let archive = button_in(&shell, "Archive", 44., height);
        let below = archive.absolute_position().y + archive.size().height;
        // `.sb-view-head .seg`: pressed-state buttons (aria-pressed), then Sort projects,
        // off with its reason until the native app has the sort menu.
        let switch = element(&shell, "Projects", AccessibleRole::Button);
        assert_eq!(
            switch.accessible_checked(),
            Some(true),
            "Projects is the chosen view"
        );
        let sort = element(&shell, "Sort projects", AccessibleRole::Button);
        assert_eq!(sort.accessible_enabled(), Some(false));
        assert!(
            (sort.absolute_position().y + sort.size().height / 2.
                - (switch.absolute_position().y + switch.size().height / 2.))
                .abs()
                <= 1.,
            "on the switch's line"
        );
        let top = switch.absolute_position().y;
        assert!(
            top >= below && top - below <= 24.,
            "the list starts {} px under Archive at {width}x{height}",
            top - below
        );
        let alpha = row(&shell, "Alpha, Needs you 1");
        assert!(alpha.absolute_position().y > top && alpha.absolute_position().y - top <= 60.);
        tops.push((top, alpha.absolute_position().y));
    }
    assert!(
        tops.windows(2).all(|pair| pair[0] == pair[1]),
        "the window height moves nothing: {tops:?}"
    );
}

#[test]
fn the_page_content_starts_at_the_top_of_the_page_area_at_every_height() {
    let mut tops = Vec::new();
    for (width, height) in [(1280., 800.), (1280., 540.), (1280., 1080.)] {
        let shell = seeded(width, height);
        // Home's first section heading (home.tsx: Needs you, with its count).
        let heading = ElementHandle::find_by_accessible_label(shell.window(), "Needs you, 2")
            .find(|element| {
                element.accessible_role() == Some(AccessibleRole::Text)
                    && element.absolute_position().x > 272.
                    && element.absolute_position().y > 44.
            })
            .expect("the Needs you heading in the page area");
        tops.push(heading.absolute_position().y);
    }
    assert!(
        tops[0] < 200.,
        "the heading sits at the page's top, not its middle: {tops:?}"
    );
    assert!(
        tops.windows(2).all(|pair| pair[0] == pair[1]),
        "the window height moves nothing: {tops:?}"
    );
}

#[test]
fn the_sidebar_shows_the_project_tree_and_opens_projects_and_tasks() {
    let shell = seeded(1280., 800.);
    let w = shell.window();
    // Rows below the destinations, in the docked 272 px column.
    // `.sidebar-e .proj`: 32 px, with its signal (`.proj .sig`) in its name.
    let alpha = row(&shell, "Alpha, Needs you 1");
    assert_eq!(alpha.size().height, 32.);
    assert!(alpha.absolute_position().x < 272.);
    // `.sb-scroll > section { margin-inline-end: 10px }`: rows end 18 px before the
    // column's edge.
    let task = row(&shell, "Fix the login form — Working");
    assert_eq!(task.size().height, 32.);
    assert_eq!(
        task.absolute_position().x + task.size().width,
        272. - 8. - 10.
    );
    let nested = row(&shell, "Answer the schema question — Needs you");
    assert!(
        nested.absolute_position().y < task.absolute_position().y,
        "the sprint's tasks first"
    );

    // Select a task.
    click(&task);
    assert_eq!(w.get_address(), "/m/local/t/t1");
    assert_eq!(w.get_crumb(), "Fix the login form");
    assert_eq!(
        row(&shell, "Fix the login form — Working")
            .accessible_description()
            .as_deref(),
        Some("Current page")
    );
    // Select a folded project: its board opens and its tasks show.
    assert!(
        ElementHandle::find_by_accessible_label(w, "Review the cache change — Review")
            .next()
            .is_none()
    );
    click(&row(&shell, "Beta, In review 1"));
    assert_eq!(w.get_address(), "/m/local/p/beta/board");
    assert_eq!(w.get_crumb(), "Beta");
    let review = row(&shell, "Review the cache change — Review");
    assert!(review.size().height > 0.);
    // The chevron hides them again and the choice is remembered.
    click(&row(&shell, "Hide tasks of Beta"));
    assert!(
        ElementHandle::find_by_accessible_label(w, "Review the cache change — Review")
            .next()
            .is_none()
    );
    assert!(!buttons(&shell, "Show tasks of Beta").is_empty());
    // "All 4" opens the project board.
    click(&row(&shell, "All 4 tasks of Alpha"));
    assert_eq!(w.get_address(), "/m/local/p/alpha/board");
}

#[test]
fn consecutive_project_groups_keep_2_px_apart() {
    // sidebar-e.css `.proj-group + .proj-group { margin-top: 2px }`: Beta's group
    // starts 2 px under the last row of Alpha's group (its "All 4").
    let shell = seeded(1280., 800.);
    let all = row(&shell, "All 4 tasks of Alpha");
    let beta = row(&shell, "Beta, In review 1");
    assert_eq!(beta.size().height, 32.);
    assert_eq!(
        beta.absolute_position().y,
        all.absolute_position().y + all.size().height + 2.
    );
}

#[test]
fn the_archive_tab_keeps_its_count_off_a_badge() {
    // sidebar-e.css `.nav.sb-tab[data-tooltip="Archive"] .count { display: none }`.
    let shell = seeded(1280., 800.);
    let w = shell.window();
    let badges = || ElementHandle::find_by_element_id(w, "ShellNavTab::count").count();
    assert!(badges() > 0, "the Inbox count is a badge");
    let mut items: Vec<ShellNavItem> = w.get_nav_items().iter().collect();
    assert_eq!(items[1].id, "inbox");
    assert_eq!(items[5].id, "archive");
    items[1].count = SharedString::new();
    items[5].count = "128".into();
    w.set_nav_items(ModelRc::new(VecModel::from(items)));
    advance(0);
    assert_eq!(badges(), 0, "no badge on the Archive tab");
}

#[test]
fn projects_and_active_work_switch_and_are_remembered() {
    let shell = seeded(1280., 800.);
    let w = shell.window();
    assert_eq!(w.get_sidebar_view(), "projects");
    let active = ElementHandle::find_by_accessible_label(w, "Active work")
        .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
        .expect("the Active work segment");
    click(&active);
    assert_eq!(w.get_sidebar_view(), "active");
    let side = shell.side_items();
    assert_eq!(side[0].title, "Active work");
    assert!(
        side.iter()
            .all(|item| item.title != "Write the release notes"),
        "finished work is not active"
    );
    assert!(side
        .iter()
        .any(|item| item.title == "Answer the schema question"));
    assert_eq!(
        shell.state.borrow().prefs.get(sidebar::VIEW_KEY),
        json!("active"),
        "remembered"
    );
}

#[test]
fn opening_a_changed_task_marks_it_seen_and_keeps_the_marks() {
    let store = SharedStorage(Rc::new(RefCell::new(Box::new(MemoryStorage::default()))));
    // An earlier run saw the seeded state: its marks, kept in storage, are the baseline.
    {
        let _earlier = seeded_with(
            1280.,
            800.,
            &seed::demo(),
            ShellStorage {
                state: Box::new(store.clone()),
                prefs: Box::new(MemoryStorage::default()),
            },
        );
    }
    assert!(store.get(&client::unseen_key("local")).unwrap().is_some());
    let mut later = seed::demo();
    later.boards[0].1[0] = seed::task("t1", "alpha", "Fix the login form", "needs_you", None);
    let shell = seeded_with(
        1280.,
        800.,
        &later,
        ShellStorage {
            state: Box::new(store.clone()),
            prefs: Box::new(MemoryStorage::default()),
        },
    );
    let unseen = row(&shell, "Fix the login form — Needs you — new update");
    click(&unseen);
    assert_eq!(shell.window().get_address(), "/m/local/t/t1");
    assert!(ElementHandle::find_by_accessible_label(
        shell.window(),
        "Fix the login form — Needs you — new update"
    )
    .next()
    .is_none());
    assert!(
        !buttons(&shell, "Fix the login form — Needs you").is_empty(),
        "seen now"
    );
    let kept = store.get(&client::unseen_key("local")).unwrap().unwrap();
    assert_eq!(Some(kept), shell.state.borrow().client.legacy_marks());
}

#[derive(Default)]
struct WorkLog(RefCell<Vec<String>>);

impl TabWork for WorkLog {
    fn resume(&self, tab: u64, route: &Route) {
        self.0.borrow_mut().push(format!(
            "resume {tab} {}",
            workspace_client_core::nav::router::href_of(route)
        ));
    }
    fn pause(&self, tab: u64) {
        self.0.borrow_mut().push(format!("pause {tab}"));
    }
}

impl WorkLog {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

#[test]
fn tabs_open_switch_and_close_and_only_the_tab_on_view_works() {
    let shell = seeded(1280., 800.);
    let w = shell.window();
    let work = Rc::new(WorkLog::default());
    shell.set_tab_work(work.clone());
    assert_eq!(work.take(), ["resume 1 /m/local"]);
    assert_eq!(tab_titles(&shell), ["Home"]);

    click(&button_in(&shell, "Inbox", 44., 800.));
    assert_eq!(
        work.take(),
        ["pause 1", "resume 1 /m/local/inbox"],
        "a new page restarts its work"
    );
    // New tab: Home in a second tab; the first pauses in the background.
    click(&element(&shell, "New tab", AccessibleRole::Button));
    assert_eq!(tab_titles(&shell), ["Inbox", "Home"]);
    assert_eq!(w.get_active_tab(), "2");
    assert_eq!(w.get_address(), "/m/local");
    assert!(!w.get_can_go_back(), "the new tab has its own history");
    assert_eq!(work.take(), ["pause 1", "resume 2 /m/local"]);
    assert_eq!(shell.live_tab(), Some((2, "/m/local".into())));

    // Back and Forward stay within the tab on view.
    click(&row(&shell, "Fix the login form — Working"));
    assert_eq!(tab_titles(&shell), ["Inbox", "Fix the login form"]);
    click(&band_button(&shell, "Back"));
    assert_eq!(w.get_address(), "/m/local");
    work.take();

    // Switch back to the first tab by its tab: its own history is back.
    click(&element(&shell, "Inbox", AccessibleRole::Tab));
    assert_eq!(w.get_active_tab(), "1");
    assert_eq!(w.get_address(), "/m/local/inbox");
    assert_eq!(work.take(), ["pause 2", "resume 1 /m/local/inbox"]);
    click(&band_button(&shell, "Back"));
    assert_eq!(w.get_address(), "/m/local");
    click(&band_button(&shell, "Forward"));
    assert_eq!(w.get_address(), "/m/local/inbox");
    // The second tab kept Forward to the task.
    click(&element(&shell, "Home", AccessibleRole::Tab));
    assert!(w.get_can_go_forward());
    click(&band_button(&shell, "Forward"));
    assert_eq!(w.get_address(), "/m/local/t/t1");

    // Close the tab on view: the first tab shows again; closing the last leaves Home.
    work.take();
    click(&row(&shell, "Close Fix the login form"));
    assert_eq!(tab_titles(&shell), ["Inbox"]);
    assert_eq!(w.get_address(), "/m/local/inbox");
    assert_eq!(work.take(), ["pause 2", "resume 1 /m/local/inbox"]);
    click(&row(&shell, "Close Inbox"));
    assert_eq!(tab_titles(&shell), ["Home"]);
    assert_eq!(w.get_address(), "/m/local");
    assert_ne!(w.get_active_tab(), "1");
}

#[test]
fn a_background_tab_keeps_its_page_layout() {
    let shell = seeded(1280., 800.);
    let first = shell.tabs().0;
    let second = shell.add_tab();
    // The first tab, now in the background, left its page scrolled by 120 px.
    shell
        .state
        .borrow_mut()
        .nav
        .keep_layout(first, TabLayout { page_offset: 120. });
    // Showing it again keeps the second tab's layout as it is on screen and asks the
    // page to go back to 120 px. The placeholder page is too short to scroll, so the
    // window clamps the offset to the top; the kept layout is unchanged.
    shell.select_tab(first);
    assert_eq!(shell.state.borrow().nav.layout(first).page_offset, 120.);
    assert_eq!(
        shell.state.borrow().nav.layout(second),
        TabLayout::default()
    );
    assert_eq!(shell.window().get_page_offset(), 0.);
    shell.select_tab(second);
    assert_eq!(shell.window().get_page_offset(), 0.);
    assert_eq!(shell.tabs().1, [first, second]);
}

#[test]
fn home_on_a_machine_without_projects_says_so() {
    let shell = seeded_with(
        1280.,
        800.,
        &seed::Seed::new("local"),
        ShellStorage::memory(),
    );
    let w = shell.window();
    assert_eq!(w.get_page(), ShellPage::NoProjects);
    assert_eq!(w.get_page_title(), startup::NO_PROJECTS);
    assert_eq!(w.get_page_message(), startup::NO_PROJECTS_NOTE);
    assert!(
        ElementHandle::find_by_accessible_label(w, sidebar::NO_PROJECTS)
            .next()
            .is_some()
    );
}

#[test]
fn the_sidebar_loads_as_one_skeleton_until_every_board_is_read() {
    let shell = open(1280., 800.);
    for event in &seed::demo().events()[..4] {
        shell.accept(event);
    }
    advance(0);
    let items = shell.side_items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, sidebar::SideKind::Loading);
    assert!(
        ElementHandle::find_by_accessible_label(shell.window(), sidebar::LOADING)
            .next()
            .is_some()
    );
}

#[test]
fn the_phone_frame_lists_projects_on_the_first_page_with_touch_rows() {
    let shell = seeded(390., 844.);
    let w = shell.window();
    w.global::<workspace_slint_ui::Theme>()
        .set_reduced_motion(true);
    assert!(w.get_phone() && w.get_touch_layout());
    // The phone frame has no tab strip (phone.css: "No tabs, window buttons or drag
    // region"); its title band names the page.
    assert!(!ElementHandle::find_by_accessible_label(w, "Home")
        .any(|element| element.accessible_role() == Some(AccessibleRole::Tab)));
    assert!(
        ElementHandle::find_by_accessible_label(w, "Home").any(|element| element.accessible_role()
            == Some(AccessibleRole::Text)
            && element.absolute_position().y < 56.
            && element.size().height > 0.)
    );
    click(&button_in(&shell, "Menu", 0., 56.));
    settle();
    assert_eq!(w.get_top_page(), KitPane::Sidebar);
    // The sidebar page starts with the machine (PhoneDrawerHead); Settings is in its head
    // (`.sb-head`) as a 44 px control.
    assert!(
        ElementHandle::find_by_accessible_label(w, "Machines. This computer, Connected")
            .any(|element| element.size().height > 0. && element.absolute_position().y < 56.)
    );
    assert_eq!(button_in(&shell, "Settings", 0., 200.).size().height, 44.);
    let task = row(&shell, "Fix the login form — Working");
    assert_eq!(task.size().height, 52., "the enlarged touch row");
    assert!(row(&shell, "Hide tasks of Alpha").size().width >= 44.);
    click(&task);
    settle();
    assert_eq!(w.get_address(), "/m/local/t/t1");
    assert_eq!(
        w.get_top_page(),
        KitPane::Conversation,
        "a row opens its page"
    );
}

#[test]
fn ctrl_b_toggles_the_sidebar_and_ctrl_alt_b_the_inspector() {
    let shell = open(1280., 800.);
    let w = shell.window();
    let control = |text: &str, alt: bool| {
        let mut events = vec![Key::Control.into()];
        if alt {
            events.push(Key::Alt.into());
        }
        let modifiers: Vec<SharedString> = events;
        for modifier in &modifiers {
            w.window().dispatch_event(WindowEvent::KeyPressed {
                text: modifier.clone(),
            });
        }
        key(&shell, text);
        for modifier in modifiers.iter().rev() {
            w.window().dispatch_event(WindowEvent::KeyReleased {
                text: modifier.clone(),
            });
        }
        settle();
    };
    control("b", false);
    assert_eq!(w.get_sidebar_presentation(), P::Hidden);
    control("b", false);
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    control("b", true);
    assert_eq!(w.get_inspector_presentation(), P::Docked);
}
