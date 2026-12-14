//! Register a screen/state here with its applicable sizes and one setup callback.
//! The callback drives the same application shell on both backends. Return a
//! separate assertion callback for geometry that needs to settle after input.

use cortex_workspace_slint_desktop::shell::{
    client::{unseen_key, ClientIndex},
    seed::{self, Seed},
    Shell, ShellOptions, ShellStorage,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use slint::platform::Key;
use slint::{
    platform::{PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, Model,
};
use workspace_slint_ui::{
    BoardState, ConvState, HomeState, KitPane, KitPanePresentation as P, ShellBand, ShellPage,
    Typography,
};

pub type Size = (u32, u32);
const SMALL: Size = (960, 540);
const MEDIUM: Size = (1280, 800);
const LARGE: Size = (1920, 1080);
const PHONE: Size = (390, 844);
const ALL: &[Size] = &[SMALL, MEDIUM, LARGE, PHONE];

/// Every transition clip `scripts/native-record-transitions.sh` records, with the
/// window size it is recorded at. `board-crossing` comes from the `native_board_crossing`
/// example at its default 1280 x 800; the others from [`record`]. The evidence verifier
/// requires exactly these clips, each at its size.
pub const RECORDINGS: &[(&str, Size)] = &[
    ("board-crossing", MEDIUM),
    ("work-panel-sheet", SMALL),
    ("page-switch", MEDIUM),
    ("feed-insert", LARGE),
    ("phone-stack", PHONE),
];

type Check = fn(&Shell, Size);

struct Scenario {
    screen: &'static str,
    state: &'static str,
    sizes: &'static [Size],
    setup: Check,
    check: Check,
    idle_at: Option<Size>,
    after_capture: Option<Check>,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        screen: "home",
        state: "first-view",
        sizes: ALL,
        setup: seeded,
        check: home,
        idle_at: Some(MEDIUM),
        after_capture: None,
    },
    Scenario {
        screen: "sidebar",
        state: "project-tree",
        sizes: ALL,
        setup: open_sidebar,
        check: sidebar,
        idle_at: None,
        after_capture: Some(sidebar_after_capture),
    },
    Scenario {
        screen: "shell",
        state: "not-found",
        sizes: ALL,
        setup: open_missing,
        check: not_found,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "shell",
        state: "offline-stale",
        sizes: ALL,
        setup: disconnect,
        check: offline,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "inspector",
        state: "sheet",
        sizes: &[SMALL],
        setup: open_inspector,
        check: sheet,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "inspector",
        state: "docked",
        sizes: &[MEDIUM],
        setup: open_inspector,
        check: docked,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "work-panel",
        state: "all-docked",
        sizes: &[LARGE],
        setup: open_all,
        check: all_docked,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "conversation",
        state: "question",
        sizes: &[SMALL, MEDIUM, LARGE],
        setup: open_conversation,
        check: conversation_question,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "conversation",
        state: "result",
        sizes: &[MEDIUM, LARGE],
        setup: open_result_conversation,
        check: conversation_result,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "conversation",
        state: "loading",
        sizes: &[MEDIUM],
        setup: open_loading_conversation,
        check: conversation_loading,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "conversation",
        state: "work-panel-sheet",
        sizes: &[SMALL],
        setup: open_conversation_sheet,
        check: conversation_sheet,
        idle_at: None,
        after_capture: Some(conversation_sheet_close),
    },
    Scenario {
        screen: "board",
        state: "columns",
        sizes: &[SMALL, MEDIUM, LARGE],
        setup: open_board,
        check: board_columns,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "board",
        state: "crossed",
        sizes: &[MEDIUM],
        setup: open_crossed_board,
        check: board_crossed,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "board",
        state: "empty",
        sizes: &[MEDIUM],
        setup: open_empty_board,
        check: board_empty,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "inspector",
        state: "phone-stack",
        sizes: &[PHONE],
        setup: open_inspector,
        check: phone_stack,
        idle_at: None,
        after_capture: Some(inspector_back),
    },
    Scenario {
        screen: "conversation",
        state: "phone",
        sizes: &[PHONE],
        setup: open_phone_conversation,
        check: phone_conversation,
        idle_at: None,
        after_capture: Some(phone_conversation_back),
    },
    Scenario {
        screen: "settings",
        state: "defaults",
        sizes: ALL,
        setup: open_settings,
        check: settings_defaults,
        idle_at: None,
        after_capture: None,
    },
    Scenario {
        screen: "settings",
        state: "failed",
        sizes: &[MEDIUM],
        setup: open_failed_settings,
        check: settings_failed,
        idle_at: None,
        after_capture: None,
    },
];

#[derive(Clone, Copy)]
pub struct Case {
    scenario: &'static Scenario,
    pub size: Size,
    dark: bool,
}

pub fn cases() -> Vec<Case> {
    SCENARIOS
        .iter()
        .flat_map(|scenario| {
            scenario.sizes.iter().flat_map(move |&size| {
                [false, true].map(|dark| Case {
                    scenario,
                    size,
                    dark,
                })
            })
        })
        .collect()
}

impl Case {
    pub fn screen(self) -> &'static str {
        self.scenario.screen
    }
    pub fn state(self) -> &'static str {
        self.scenario.state
    }
    pub fn theme(self) -> &'static str {
        if self.dark {
            "dark"
        } else {
            "light"
        }
    }
    pub fn dimensions(self) -> String {
        format!("{}x{}", self.size.0, self.size.1)
    }
    pub fn file(self) -> String {
        format!(
            "{}-{}-{}-{}.png",
            self.screen(),
            self.state(),
            self.dimensions(),
            self.theme()
        )
    }

    pub fn shell(self) -> Shell {
        // Establish a real seen baseline for the changed-task fixture, through the
        // client mirror's normal encoding. Nothing is read from disk.
        let mut storage = ShellStorage::memory();
        if self.screen() == "sidebar" && self.state() == "project-tree" {
            storage.prefs.set("cw.ws.pins", r#"["t5"]"#).unwrap();
            let mut baseline = ClientIndex::new("local", None);
            for event in seed::demo().events() {
                baseline.accept(&event);
            }
            storage
                .state
                .set(&unseen_key("local"), &baseline.legacy_marks().unwrap())
                .unwrap();
        }
        let shell = Shell::new(
            ShellOptions {
                size: Some((self.size.0 as f32, self.size.1 as f32)),
                dark: self.dark,
                ..ShellOptions::default()
            },
            storage,
        );
        // Pixel reference evidence uses 100% text scaling even on a scaled host.
        shell.window().global::<Typography>().set_text_scale(1.);
        shell
    }

    pub fn setup(self, shell: &Shell) {
        (self.scenario.setup)(shell, self.size);
    }

    pub fn check(self, shell: &Shell) {
        let w = shell.window().window();
        assert_eq!((w.size().width, w.size().height), self.size);
        assert_eq!(w.scale_factor(), 1.);
        check_title_band(shell, self.size);
        (self.scenario.check)(shell, self.size);
    }

    pub fn after_capture(self, shell: &Shell) {
        if let Some(action) = self.scenario.after_capture {
            action(shell, self.size);
        }
    }

    pub fn check_idle(self) -> bool {
        self.scenario.idle_at == Some(self.size)
    }
}

fn feed(shell: &Shell, seed: &Seed) {
    for event in seed.events() {
        shell.accept(&event);
    }
}

fn seeded(shell: &Shell, _: Size) {
    feed(shell, &seed::demo());
}

fn home(shell: &Shell, _: Size) {
    let w = shell.window();
    assert!(w.get_framed());
    assert_eq!(shell.href(), "/m/local");
    assert_eq!(w.get_page(), ShellPage::Home);
    let facts: Vec<_> = w
        .get_facts()
        .iter()
        .map(|fact| fact.text.to_string())
        .collect();
    assert_eq!(facts, ["2 projects", "2 working", "2 need you"]);
    check_home(shell, size_of(shell));
}

fn size_of(shell: &Shell) -> Size {
    let size = shell.window().window().size();
    (size.width, size.height)
}

/// The spoken name of Home's first Needs you line ("Kind: what it asks").
fn first_need(shell: &Shell) -> String {
    let need = shell
        .window()
        .get_home_needs()
        .row_data(0)
        .expect("a Needs you line");
    format!("{}: {}", need.kind, need.ask)
}

/// The page group named `label` that lies lowest (the page area's own group, not a
/// phone stack page of the same name).
fn page_group(shell: &Shell, label: &str, size: Size) -> ElementHandle {
    ElementHandle::find_by_accessible_label(shell.window(), label)
        .filter(|item| {
            item.accessible_role() == Some(AccessibleRole::Groupbox)
                && item.size().height > 0.
                && item.absolute_position().y + item.size().height <= size.1 as f32 + 0.5
        })
        .max_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y))
        .unwrap_or_else(|| panic!("missing the {label} page"))
}

/// Home (home.tsx): the Needs you heading 24 px (phone: 16 px) under the page top, its lines (44 px,
/// or at least 52 px in the phone's touch layout) inside `.home`'s 24 px sides (16 px
/// on the phone) and at most 1240 px wide, then the project lines (38 px; on the phone
/// the webview's stacked card under `@container ptable (max-width: 560px)`: a 1 px top
/// line, 8 px padding, the name and counts lines of 20 px each 4 px apart and 8 px
/// padding, 61 px, as phone_tests.rs asserts). Every Home press target is at least
/// 44 px tall.
fn check_home(shell: &Shell, size: Size) {
    let w = shell.window();
    let touch = size == PHONE;
    assert_eq!(w.get_home().state, HomeState::Ready);
    let page = page_group(shell, "Home", size);
    let heading = element(shell, "Needs you, 2", AccessibleRole::Text, size);
    assert_eq!(
        heading.absolute_position().y - page.absolute_position().y,
        if touch { 16. } else { 24. }
    );
    assert_eq!(heading.size().height, if touch { 44. } else { 32. });
    let line = element(shell, &first_need(shell), AccessibleRole::Button, size);
    if touch {
        assert!(
            line.size().height >= 52.,
            "a phone Needs you line is {} px",
            line.size().height
        );
    } else {
        assert_eq!(line.size().height, 44., "`.need` is 44 px");
    }
    let inset = line.absolute_position().x - page.absolute_position().x;
    let side = if touch { 16. } else { 24. };
    assert!(line.size().width <= 1240., "`.home-in` is at most 1240 px");
    if line.size().width < 1240. {
        assert_eq!(inset, side, "`.home` keeps {side} px at the sides");
    } else {
        assert!(inset >= side, "the 1240 px column is centred");
    }
    let alpha = ElementHandle::find_by_accessible_label(w, "Alpha")
        .find(|item| {
            item.accessible_role() == Some(AccessibleRole::Button)
                && item
                    .accessible_description()
                    .is_some_and(|d| d.contains("working"))
                && item.size().height > 0.
        })
        .expect("Alpha's project line");
    assert_eq!(alpha.size().height, if touch { 61. } else { 38. });
    assert!(alpha.absolute_position().y > line.absolute_position().y);
    // On the phone a task's Needs you line ends where its 44 px task menu begins
    // (`.need-shell > .ib`), so the line and its menu together span the column.
    let menu = if touch { 44. } else { 0. };
    assert_eq!(
        alpha.size().width,
        line.size().width + menu,
        "both sections share the column"
    );
}

fn button(shell: &Shell, label: &str, top: f32, bottom: f32) -> ElementHandle {
    ElementHandle::find_by_accessible_label(shell.window(), label)
        .find(|item| {
            let at = item.absolute_position();
            let size = item.size();
            item.accessible_role() == Some(AccessibleRole::Button)
                && size.width > 0.
                && size.height > 0.
                && at.y >= top
                && at.y + size.height <= bottom
        })
        .unwrap_or_else(|| panic!("missing visible button {label:?} at y={top}..{bottom}"))
}

/// A shown Text named `label` lying wholly between `top` and `bottom`.
fn text_in_band(shell: &Shell, label: &str, top: f32, bottom: f32) -> ElementHandle {
    ElementHandle::find_by_accessible_label(shell.window(), label)
        .find(|item| {
            let at = item.absolute_position();
            let size = item.size();
            item.accessible_role() == Some(AccessibleRole::Text)
                && size.width > 0.
                && size.height > 0.
                && at.y >= top
                && at.y + size.height <= bottom
        })
        .unwrap_or_else(|| panic!("missing shown text {label:?} at y={top}..{bottom}"))
}

fn check_title_band(shell: &Shell, size: Size) {
    let w = shell.window();
    let width = size.0 as f32;
    let maximize = if w.get_window_maximized() {
        "Restore"
    } else {
        "Maximize"
    };
    // The phone frame has one title band and no window controls (phone.css: "No tabs,
    // window buttons or drag region").
    if w.get_phone() {
        for label in ["Minimize", maximize, "Close window"] {
            assert!(
                ElementHandle::find_by_accessible_label(w, label)
                    .all(|item| item.size().width == 0. || item.size().height == 0.),
                "the phone frame shows no {label} control"
            );
        }
        return;
    }
    for label in ["Minimize", maximize, "Close window"] {
        let control = button(shell, label, 0., 44.);
        let left = control.absolute_position().x;
        let right = left + control.size().width;
        assert!(
            left >= 0. && right <= width,
            "{label} at x={left}..{right} is outside the {width} px window"
        );
    }

    // Only the full title band has a place. At the harness's fixed text scale,
    // two em leave room for more than an ellipsis in the seeded place names.
    if w.get_framed() && !w.get_phone() {
        let crumb = w.get_crumb();
        assert!(!crumb.trim().is_empty(), "the title band has no place name");
        let label = format!("Place: {crumb}");
        let place = ElementHandle::find_by_accessible_label(w, &label)
            .find(|item| item.accessible_role() == Some(AccessibleRole::Text))
            .expect("the title band's accessible place");
        let at = place.absolute_position();
        let bounds = place.size();
        let min_width = 2. * w.global::<Typography>().get_ui_size();
        assert!(
            bounds.width >= min_width
                && bounds.height > 0.
                && at.x >= 0.
                && at.x + bounds.width <= width
                && at.y >= 0.
                && at.y + bounds.height <= 44.,
            "{label} at {at:?} with size {bounds:?} is clipped or has less than {min_width} px"
        );
    }
}

fn click(shell: &Shell, item: &ElementHandle) {
    let at = item.absolute_position();
    let size = item.size();
    let position = LogicalPosition::new(at.x + size.width / 2., at.y + size.height / 2.);
    let button = PointerEventButton::Left;
    let window = shell.window().window();
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
}

/// A stack page's Back (the Inspector and work panel pages): in the 56 px bar.
fn stack_back(shell: &Shell) -> ElementHandle {
    button(shell, "Back", 0., 56.)
}

/// The phone title band's Menu, which goes back to the stack's first page.
fn menu(shell: &Shell) -> ElementHandle {
    button(shell, "Menu", 0., 56.)
}

fn open_sidebar(shell: &Shell, size: Size) {
    let mut changed = seed::demo();
    changed.boards[0].1[0] = seed::task("t1", "alpha", "Fix the login form", "needs_you", None);
    feed(shell, &changed);
    if size == PHONE {
        click(shell, &menu(shell));
    }
}

fn sidebar(shell: &Shell, size: Size) {
    let w = shell.window();
    let (width, height) = size;
    let column = if size == PHONE {
        assert!(w.get_phone() && w.get_touch_layout());
        assert_eq!(
            w.get_top_page(),
            KitPane::Sidebar,
            "Back reaches the first stack page"
        );
        width as f32
    } else {
        assert_eq!(w.get_sidebar_presentation(), P::Docked);
        assert_eq!(w.get_laid_out_sidebar(), 272.);
        272.
    };

    let rows = shell.side_items();
    assert!(rows.iter().any(|row| row.id == "t3" && row.nested));
    assert!(rows.iter().any(|row| row.id == "t1" && row.unseen));
    // A sidebar row, not a Home line of the same name beside it.
    let row = |label: &str| {
        ElementHandle::find_by_accessible_label(shell.window(), label)
            .find(|item| {
                let at = item.absolute_position();
                let extent = item.size();
                item.accessible_role() == Some(AccessibleRole::Button)
                    && extent.width > 0.
                    && extent.height > 0.
                    && at.x + extent.width <= column + 0.5
                    && at.y >= 44.
                    && at.y + extent.height <= height as f32
            })
            .unwrap_or_else(|| panic!("missing sidebar row {label:?}"))
    };
    // A project row's name carries its signal (`.proj .sig`).
    let spoken = |title: &str| {
        rows.iter()
            .find(|row| row.title == title)
            .map(|row| row.spoken.to_string())
            .unwrap_or_else(|| panic!("no sidebar row titled {title:?}"))
    };
    let alpha = row(&spoken("Alpha"));
    let sprint = rows
        .iter()
        .find(|row| row.title == "Sprint: Native shell")
        .unwrap();
    let sprint = row(&sprint.spoken);
    let nested = row("Answer the schema question — Needs you");
    let unseen = row("Fix the login form — Needs you — new update");
    // The shared selector puts standalone Needs you work before sprint groups.
    let ys = [alpha, unseen, sprint, nested.clone()].map(|item| {
        let at = item.absolute_position();
        assert!(
            at.x >= 0. && at.x + item.size().width <= column,
            "{at:?} outside sidebar"
        );
        at.y
    });
    assert!(
        ys.windows(2).all(|pair| pair[0] < pair[1]),
        "row order {ys:?}"
    );
    assert_eq!(nested.size().height, if size == PHONE { 52. } else { 32. });
    // At 540 px the head and the anchored foot leave Beta below the list's fold, as in
    // the webview; the list scrolls to it.
    if size != PHONE && size != SMALL {
        assert!(row(&spoken("Beta")).absolute_position().y > ys[3]);
    }
    if size != PHONE {
        // `.sb-foot` keeps only Help (the engine limits are not read natively).
        for label in ["Help and shortcuts"] {
            let foot = ElementHandle::find_by_accessible_label(shell.window(), label)
                .find(|item| {
                    item.accessible_role() == Some(AccessibleRole::Button)
                        && item.size().height > 0.
                })
                .unwrap_or_else(|| panic!("missing foot control {label:?}"));
            let bottom = foot.absolute_position().y + foot.size().height;
            assert!(
                bottom <= height as f32 && bottom >= height as f32 - 42.,
                "{label} is anchored in the foot, not at {bottom}"
            );
        }
    }
}

fn sidebar_after_capture(shell: &Shell, size: Size) {
    if size == PHONE {
        shell
            .window()
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(200., 700.),
                delta_x: 0.,
                delta_y: -300.,
            });
        // The project row's name carries its signal (`.proj .sig`).
        let beta = shell
            .side_items()
            .iter()
            .find(|row| row.title == "Beta")
            .map(|row| row.spoken.to_string())
            .expect("Beta's row");
        button(shell, &beta, 44., size.1 as f32);
    }
}

fn open_missing(shell: &Shell, size: Size) {
    seeded(shell, size);
    shell.open_href("/no/such/place");
}

fn not_found(shell: &Shell, size: Size) {
    let w = shell.window();
    assert_eq!(w.get_page(), ShellPage::NotFound);
    assert_eq!(w.get_page_message(), "This page does not exist");
    button(shell, "Back to Home", 44., size.1 as f32);
}

fn disconnect(shell: &Shell, size: Size) {
    seeded(shell, size);
    for event in seed::demo().offline() {
        shell.accept(&event);
    }
}

fn offline(shell: &Shell, size: Size) {
    let w = shell.window();
    assert_eq!(w.get_band(), ShellBand::Lost);
    assert_eq!(w.get_page(), ShellPage::Home);
    assert!(
        shell.side_items().iter().any(|row| row.title == "Alpha"),
        "cached project retained"
    );
    button(shell, "Retry", 44., size.1 as f32);
}

fn open_inspector(shell: &Shell, size: Size) {
    seeded(shell, size);
    click_inspector(shell, size);
}

fn click_inspector(shell: &Shell, size: Size) {
    // The phone title band's Details opens the Inspector page (PhoneBar in frame.tsx).
    let inspector = if size == PHONE {
        button(shell, "Details", 0., 56.)
    } else {
        button(shell, "Inspector", 0., 44.)
    };
    assert_eq!(
        inspector.size().height,
        if size == PHONE { 44. } else { 28. }
    );
    click(shell, &inspector);
}

fn open_all(shell: &Shell, size: Size) {
    seeded(shell, size);
    // A 1920 px window shows the Inspector until the owner chooses (`inspectorVisible`).
    if !shell.window().get_inspector_open() {
        click_inspector(shell, size);
    }
    // Home's band offers the Inspector's toggle only; a task's offers the work panel's
    // (TaskWorkToggle), so the work panel is opened directly.
    shell.open_pane(KitPane::Detail);
    // An input event lets the docks see the change now, as a press would.
    shell
        .window()
        .window()
        .dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(600., 300.),
        });
}

fn sheet(shell: &Shell, size: Size) {
    let w = shell.window();
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    assert_eq!(w.get_laid_out_sidebar(), 272.);
    assert_eq!(w.get_laid_out_conversation(), 688.);
    assert_eq!(w.get_inspector_presentation(), P::Sheet);
    assert!(w.get_sheet_presented());
    assert_eq!(w.get_sheet_width(), 340.);
    // The accessible "Close inspector" button is the full-body scrim, not
    // the sheet itself. Inspect the popup's expanded group for panel geometry.
    assert!(
        ElementHandle::find_by_accessible_label(w, "Close inspector")
            .any(|item| item.accessible_role() == Some(AccessibleRole::Button))
    );
    let panel = ElementHandle::find_by_accessible_label(w, "Inspector")
        .find(|item| {
            item.accessible_role() == Some(AccessibleRole::Groupbox) && item.size().width == 340.
        })
        .expect("laid-out Inspector sheet");
    assert_eq!(panel.absolute_position().x, size.0 as f32 - 340.);
}

fn docked(shell: &Shell, _: Size) {
    let w = shell.window();
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    assert_eq!(w.get_inspector_presentation(), P::Docked);
    assert_eq!(w.get_detail_presentation(), P::Hidden);
    assert_eq!(w.get_laid_out_sidebar(), 272.);
    assert_eq!(w.get_laid_out_inspector(), 340.);
    assert_eq!(w.get_laid_out_conversation(), 668.);
    assert!(!w.get_sheet_presented());
}

fn all_docked(shell: &Shell, _: Size) {
    let w = shell.window();
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    assert_eq!(w.get_inspector_presentation(), P::Docked);
    assert_eq!(w.get_detail_presentation(), P::Docked);
    assert_eq!(w.get_laid_out_sidebar(), 272.);
    assert_eq!(w.get_laid_out_inspector(), 340.);
    assert_eq!(w.get_laid_out_detail(), 560.);
    assert_eq!(w.get_laid_out_conversation(), 748.);
    assert!(!w.get_sheet_presented());
}

fn inspector_back(shell: &Shell, _: Size) {
    click(shell, &stack_back(shell));
    assert_eq!(
        shell.window().get_top_page(),
        KitPane::Conversation,
        "Back pops Inspector"
    );
}

/// A laid-out element named `label` with `role`, wholly inside the window.
fn element(shell: &Shell, label: &str, role: AccessibleRole, size: Size) -> ElementHandle {
    shown(shell, label, role, size).unwrap_or_else(|| panic!("missing laid-out {role:?} {label:?}"))
}

/// The status capsule's words while a question waits (`Coordinator, ` and
/// `shell::conversation::WAITING`, session.tsx `liveStatus`).
const CAPSULE_WAITING: &str = "Coordinator, waiting for your answer";

/// The conversation's dock: the composer, or while a question waits the folded
/// composer (composer.tsx `folded`, `.mc-fold-surface`, "Task composer") with
/// `Send a separate message to the coordinator`. Returns it and whether it is folded.
fn dock(shell: &Shell, size: Size) -> (ElementHandle, bool) {
    match shown(shell, "Task composer", AccessibleRole::Groupbox, size) {
        Some(fold) => (fold, true),
        None => (
            element(shell, "Composer", AccessibleRole::Groupbox, size),
            false,
        ),
    }
}

/// The laid-out element named `label` with `role` wholly inside the window, if any.
fn shown(shell: &Shell, label: &str, role: AccessibleRole, size: Size) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(shell.window(), label).find(|item| {
        let at = item.absolute_position();
        let extent = item.size();
        item.accessible_role() == Some(role)
            && extent.width > 0.
            && extent.height > 0.
            && at.x >= 0.
            && at.y >= 0.
            && at.x + extent.width <= size.0 as f32 + 0.5
            && at.y + extent.height <= size.1 as f32 + 0.5
    })
}

/// No-paid recording fixtures; not an unattended acceptance test.
pub fn record(clip: &str) {
    use slint::Timer;
    use std::rc::Rc;
    use std::time::Duration;
    use workspace_client_core::{bootstrap::Event, diff::KeyedRows, store::StoreChanges};

    let size = match RECORDINGS.iter().find(|(name, _)| *name == clip) {
        Some(&(name, size)) if name != "board-crossing" => size,
        _ => panic!("unknown recording fixture {clip}"),
    };
    let case = cases()
        .into_iter()
        .find(|case| case.screen() == "home" && case.size == size && case.dark)
        .unwrap();
    let shell = Rc::new(case.shell());
    shell.window().show().unwrap();
    if clip == "page-switch" || clip == "phone-stack" {
        seeded(&shell, size);
    } else {
        open_conversation(&shell, size);
    }

    let stage = shell.clone();
    let clip = clip.to_owned();
    Timer::single_shot(Duration::from_millis(1700), move || match clip.as_str() {
        "work-panel-sheet" | "phone-stack" => {
            if size == PHONE {
                click_inspector(&stage, size);
            } else {
                click(&stage, &button(&stage, "Work panel", 0., 44.));
            }
            let check = stage.clone();
            Timer::single_shot(Duration::from_millis(500), move || {
                if size == PHONE {
                    phone_stack(&check, size);
                } else {
                    conversation_sheet(&check, size);
                }
            });
            let back = stage.clone();
            Timer::single_shot(Duration::from_millis(1700), move || {
                if size == PHONE {
                    inspector_back(&back, size);
                } else {
                    conversation_sheet_escape(&back, size);
                }
                Timer::single_shot(Duration::from_millis(450), move || {
                    if size != PHONE {
                        assert!(!back.window().get_sheet_presented());
                    }
                });
            });
        }
        "page-switch" => {
            stage.open_href(SETTINGS);
            assert_eq!(stage.window().get_page(), ShellPage::Settings);
        }
        "feed-insert" => {
            let demo = seed::demo();
            let rows = &demo.conversations[0].1;
            let mut later = rows.clone();
            later.push(seed::row("m7", "user", "Keep them in the tasks table."));
            let mut held = KeyedRows::default();
            held.reconcile(rows.iter().cloned().map(|row| (row.key.clone(), row)))
                .unwrap();
            let changes = held
                .reconcile(later.into_iter().map(|row| (row.key.clone(), row)))
                .unwrap();
            stage.accept(&Event::Store(Box::new(StoreChanges {
                history: Some((seed::execution("alpha", "t3"), changes)),
                ..StoreChanges::default()
            })));
            assert!(stage.conversation_keys().iter().any(|key| key == "h:m7"));
        }
        _ => unreachable!(),
    });
    Timer::single_shot(Duration::from_millis(6500), || {
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop().unwrap();
}

fn open_conversation(shell: &Shell, size: Size) {
    seeded(shell, size);
    shell.open_href("/m/local/t/t3");
}

/// The Conversation page in its main column: the dock at the bottom of the column
/// (12 px below it; `.dock` as wide as the message column, at most 656 px, centred), the page opened
/// at its latest entry (the question's Send answer above the dock), and the webview's
/// 272 px sidebar beside it. The dock is the composer with its round send control, or
/// while a question waits the folded composer with its open line.
fn check_conversation_frame(shell: &Shell, size: Size) -> f32 {
    let w = shell.window();
    assert_eq!(w.get_page(), ShellPage::Conversation);
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    let main_x = w.get_laid_out_sidebar();
    let main_width = w.get_laid_out_conversation();
    assert_eq!(main_x, 272.);
    let (composer, folded) = dock(shell, size);
    let at = composer.absolute_position();
    let width = composer.size().width;
    assert_eq!(at.y + composer.size().height, size.1 as f32 - 12.);
    // `.dock` keeps the message column's own width (`.tl-in`: 44rem less its 24 px
    // sides, 656 px), so the dock and the messages share both edges.
    assert_eq!(width, (main_width - 48.).min(656.));
    let centre = at.x + width / 2.;
    assert!(
        (centre - (main_x + main_width / 2.)).abs() <= 1.,
        "composer centre {centre} is not the main column's"
    );
    let bottom = at.y + composer.size().height;
    if folded {
        button(
            shell,
            "Send a separate message to the coordinator",
            at.y,
            bottom,
        );
        return at.y;
    }
    let send = button(shell, "Send message", at.y, bottom);
    assert_eq!(send.accessible_enabled(), Some(false));
    assert_eq!(
        (send.size().width, send.size().height),
        (32., 32.),
        "the round send control"
    );
    at.y
}

fn conversation_question(shell: &Shell, size: Size) {
    let composer_top = check_conversation_frame(shell, size);
    let w = shell.window();
    assert_eq!(w.get_conversation().state, ConvState::Ready);
    assert_eq!(
        shell.conversation_keys(),
        [
            "h:m1",
            "h:m2",
            "steps:h:m3",
            "h:m6",
            "a:w1-attempt",
            "a:w2-attempt"
        ]
    );
    // The waiting question folds the composer; its status capsule says so.
    assert!(
        shown(shell, "Task composer", AccessibleRole::Groupbox, size).is_some(),
        "the composer is folded while the question waits"
    );
    let waiting = element(shell, CAPSULE_WAITING, AccessibleRole::Text, size);
    assert!(
        waiting.absolute_position().y > composer_top,
        "said in the folded composer's capsule"
    );
    // Opened at the latest entry: the question's answer bar ends the feed, 24 px
    // (`.tl-in` bottom padding) above the dock.
    let answer = button(shell, "Send answer", 44., composer_top);
    assert_eq!(answer.accessible_enabled(), Some(false));
    assert_eq!(answer.size().height, 32.);
    // The answer bar ends the question (its card keeps 16 px below the bar, "32 px
    // above and 16 px below") and the card ends the feed (24 px above the dock): 40 px
    // from the bar to the dock when the feed is taller than its view.
    let answer_bottom = answer.absolute_position().y + answer.size().height;
    let first_row_shown = ElementHandle::find_by_accessible_label(w, "h:m1").any(|row| {
        row.accessible_role() == Some(AccessibleRole::ListItem)
            && row.absolute_position().y >= 44. + 38.
    });
    assert!(
        first_row_shown || (composer_top - answer_bottom - 40.).abs() <= 1.,
        "the card ends 16 px under its bar and the feed 24 px above the dock (gap {})",
        composer_top - answer_bottom
    );
    // The result invariant: the result is held while the question waits, folded.
    assert!(ElementHandle::find_by_accessible_label(w, "Result v1")
        .all(|item| item.size().height == 0.));
    if size == LARGE {
        // `.tl-in`: the reading column is 44rem with 24 px sides.
        let card = element(shell, "Question", AccessibleRole::Groupbox, size);
        assert_eq!(card.size().width, 656.);
        // Taller windows show the whole question card with its three choices, a column
        // of transparent rows at least 44 px tall.
        assert!(card.absolute_position().y >= 44. + 38.);
        for label in [
            "Keep them in the tasks table",
            "Move them to an archive table",
            "Decide after the release",
        ] {
            let option = element(shell, label, AccessibleRole::RadioButton, size);
            assert!(
                option.size().height >= 44.,
                "`.opt` rows are at least 44 px"
            );
            assert_eq!(option.accessible_checked(), Some(false));
        }
    }
}

/// The demo task with its question answered away: its result is no longer held.
fn open_result_conversation(shell: &Shell, _: Size) {
    let mut demo = seed::demo();
    if let Some(session) = demo.conversations[0].2.as_mut() {
        session.decisions.clear();
    }
    feed(shell, &demo);
    shell.open_href("/m/local/t/t3");
}

/// The result card (`.rcard`, no box): `Result v1` with its eyebrow, the unrun check
/// under Not passed, and the passed one folded; the composer's head names the lead worker.
fn conversation_result(shell: &Shell, size: Size) {
    let composer_top = check_conversation_frame(shell, size);
    let card = element(shell, "Result v1", AccessibleRole::Groupbox, size);
    assert!(card.absolute_position().y + card.size().height <= composer_top);
    element(shell, "Runtime result", AccessibleRole::Text, size);
    element(shell, "Not passed, 1", AccessibleRole::Text, size);
    element(shell, "Store tests: Not run", AccessibleRole::Text, size);
    element(shell, "Passed checks, 1", AccessibleRole::Button, size);
    element(
        shell,
        "Implementer, waiting for you",
        AccessibleRole::Text,
        size,
    );
    assert!(
        ElementHandle::find_by_accessible_label(shell.window(), "Question")
            .all(|item| item.size().height == 0.)
    );
}

fn open_loading_conversation(shell: &Shell, size: Size) {
    seeded(shell, size);
    shell.open_href("/m/local/t/t1");
}

fn conversation_loading(shell: &Shell, size: Size) {
    check_conversation_frame(shell, size);
    assert_eq!(shell.window().get_conversation().state, ConvState::Loading);
    assert!(shell.conversation_keys().is_empty());
    assert!(
        ElementHandle::find_by_accessible_label(shell.window(), "Loading the conversation…")
            .any(|item| item.size().height > 0.),
        "the conversation skeleton is shown"
    );
}

fn open_conversation_sheet(shell: &Shell, size: Size) {
    open_conversation(shell, size);
    // A task's band offers the work panel's toggle (TaskWorkToggle), not the Inspector's.
    assert!(
        ElementHandle::find_by_accessible_label(shell.window(), "Inspector")
            .filter(|item| item.accessible_role() == Some(AccessibleRole::Button))
            .all(|item| item.size().height == 0. || item.absolute_position().y >= 44.)
    );
    click(shell, &button(shell, "Work panel", 0., 44.));
}

/// The work panel's placeholder until its views arrive with the task screens.
const WORK_PANEL_EMPTY: &str = "Nothing is open in the work panel.";

/// The work panel opened at 960 x 540 with a pointer: it does not fit beside the
/// docked sidebar, so it is the 560 px slide-over sheet at the window's end edge over
/// the body scrim ("Close work panel"); the conversation keeps its 688 px under it.
/// The title band's Work panel toggle is drawn pressed, as the webview's
/// `aria-pressed={open()}`. The sheet is a modal popup over the body (deviation 9):
/// Escape or a press on the scrim closes it. Outside the phone shell the webview's
/// work panel has no close arrow of its own (work-dock.tsx), and neither does the sheet.
fn conversation_sheet(shell: &Shell, size: Size) {
    let w = shell.window();
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    assert_eq!(w.get_laid_out_conversation(), 688.);
    assert_eq!(w.get_detail_presentation(), P::Sheet);
    assert!(w.get_sheet_presented());
    assert_eq!(w.get_page(), ShellPage::Conversation);
    assert_eq!(w.get_sheet_width(), 560.);
    let panel = ElementHandle::find_by_accessible_label(w, "Work panel")
        .find(|item| {
            item.accessible_role() == Some(AccessibleRole::Groupbox) && item.size().width == 560.
        })
        .expect("laid-out work panel sheet");
    // Popup content reports positions inside the popup, so only x is checked here.
    assert_eq!(panel.absolute_position().x, size.0 as f32 - 560.);
    assert!(
        ElementHandle::find_by_accessible_label(w, "Close work panel")
            .any(|item| item.accessible_role() == Some(AccessibleRole::Button)),
        "the scrim closes the sheet"
    );
    assert!(
        ElementHandle::find_by_accessible_label(w, WORK_PANEL_EMPTY).any(|item| {
            item.size().height > 0. && item.absolute_position().x >= size.0 as f32 - 560.
        }),
        "the sheet says that nothing is open in it"
    );
    assert!(button(shell, "Work panel", 0., 44.).size().height > 0.);
    assert!(
        w.get_panel_toggle_pressed(),
        "the open sheet presses its toggle"
    );
}

fn conversation_sheet_escape(shell: &Shell, _: Size) {
    let window = shell.window().window();
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    window.dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    let w = shell.window();
    assert_eq!(
        w.get_sheet_pane(),
        KitPane::Conversation,
        "Escape closes the sheet"
    );
    assert_eq!(w.get_detail_presentation(), P::Hidden);
    assert!(!w.get_panel_toggle_pressed());
    assert_eq!(w.get_page(), ShellPage::Conversation);
}

/// After the capture: a press on the scrim beside the sheet closes it and the waiting
/// question stays on view at the same width. (Escape is the recording's close, and
/// `escape_closes_a_sheet_over_the_conversation` runs it through the full motion.)
fn conversation_sheet_close(shell: &Shell, _: Size) {
    let w = shell.window();
    let position = LogicalPosition::new(100., 300.);
    let button = PointerEventButton::Left;
    let window = w.window();
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(
        w.get_sheet_pane(),
        KitPane::Conversation,
        "the scrim closes the sheet"
    );
    assert_eq!(w.get_detail_presentation(), P::Hidden);
    assert!(!w.get_panel_toggle_pressed());
    assert_eq!(w.get_page(), ShellPage::Conversation);
    assert_eq!(w.get_laid_out_conversation(), 688.);
    assert!(
        w.get_conversation().question.present,
        "the question still waits"
    );
}

fn open_board(shell: &Shell, size: Size) {
    seeded(shell, size);
    shell.open_href("/m/local/board");
}

/// The webview's `.col` width for the main column: four open columns share what the two
/// 34 px strips leave of lanes 6 px narrower than the page, within 200 to 340 px.
fn board_column(shell: &Shell) -> f32 {
    ((shell.window().get_laid_out_conversation() - 6. - 2. * 34.) / 4.).clamp(200., 340.)
}

/// The demo board: the toolbar (scope, Board/List, filter), four open columns with
/// their 38 px heads, two strips with their names as one vertical word, and each card
/// 8 px inside its column, 2 px under the head, 119 px tall with a one-line title (22 px
/// more with two) and 8 px apart.
fn board_columns(shell: &Shell, size: Size) {
    let w = shell.window();
    assert_eq!(w.get_page(), ShellPage::Board);
    assert_eq!(w.get_board().state, BoardState::Ready);
    assert_eq!(w.get_sidebar_presentation(), P::Docked);
    let main_x = w.get_laid_out_sidebar();
    assert_eq!(main_x, 272.);
    let column = board_column(shell);
    let needs = element(shell, "Needs you, 1", AccessibleRole::Text, size);
    assert_eq!(needs.absolute_position().x, main_x);
    assert_eq!(
        (needs.size().width, needs.size().height),
        (column - 1., 38.)
    );
    let working = element(shell, "Working, 2", AccessibleRole::Text, size);
    assert_eq!(working.absolute_position().x, main_x + column + 34.);
    element(shell, "Not started, empty", AccessibleRole::Text, size);
    let first = element(shell, "Fix the login form", AccessibleRole::Button, size);
    let second = element(shell, "Port the board", AccessibleRole::Button, size);
    let head = working.absolute_position();
    assert_eq!(first.absolute_position().x, head.x + 8.);
    assert_eq!(first.absolute_position().y, head.y + 38. + 2.);
    assert_eq!(first.size().width, column - 17.);
    assert!(
        first.size().height == 119. || first.size().height == 141.,
        "one or two title lines"
    );
    assert_eq!(
        second.absolute_position().y,
        first.absolute_position().y + first.size().height + 8.
    );
    let scope = element(
        shell,
        "Board scope: All projects",
        AccessibleRole::Button,
        size,
    );
    assert_eq!(scope.size().height, 28.);
    element(shell, "List", AccessibleRole::Tab, size);
    element(shell, "Filter", AccessibleRole::Button, size);
    assert!(w
        .get_board_columns()
        .iter()
        .filter(|c| !c.open)
        .all(|c| !c.strip_path.is_empty()));
    if size == SMALL {
        // 688 px cannot hold four 200 px columns: the board scrolls sideways.
        assert_eq!(column, 200.);
        let track = element(
            shell,
            "Horizontal board scrollbar",
            AccessibleRole::Groupbox,
            size,
        );
        assert_eq!(track.size().height, 11.);
        assert_eq!(
            track.absolute_position().y + track.size().height,
            size.1 as f32 - 6.
        );
    } else {
        assert!(
            ElementHandle::find_by_accessible_label(w, "Horizontal board scrollbar")
                .next()
                .is_none()
        );
        for label in ["Review, 1", "Done, 1", "Ready to merge, empty"] {
            element(shell, label, AccessibleRole::Text, size);
        }
    }
    // At 1920 px the Inspector docks beside the Board (`inspectorVisible`), which
    // leaves the lanes their width between 200 and 340 px.
    if size == LARGE {
        assert!((200. ..=340.).contains(&column), "lane {column}");
    }
}

fn open_crossed_board(shell: &Shell, size: Size) {
    open_board(shell, size);
    let demo = seed::demo();
    let mut tasks = demo.boards[0].1.clone();
    tasks[0] = seed::task("t1", "alpha", "Fix the login form", "review", None);
    shell.accept(&demo.board_update("alpha", &tasks));
}

/// After t1 crossed from Working to Review: it leads Review, and Working holds t2.
fn board_crossed(shell: &Shell, size: Size) {
    let review = element(shell, "Review, 2", AccessibleRole::Text, size);
    let working = element(shell, "Working, 1", AccessibleRole::Text, size);
    let moved = element(shell, "Fix the login form", AccessibleRole::Button, size);
    let stayed = element(shell, "Port the board", AccessibleRole::Button, size);
    assert_eq!(
        moved.absolute_position().x,
        review.absolute_position().x + 8.
    );
    assert_eq!(
        moved.absolute_position().y,
        review.absolute_position().y + 40.
    );
    assert_eq!(
        stayed.absolute_position().y,
        working.absolute_position().y + 40.
    );
    let item = element(shell, "t1", AccessibleRole::ListItem, size);
    assert_eq!(
        item.accessible_value().as_deref(),
        Some("still"),
        "the crossing finished"
    );
}

fn open_empty_board(shell: &Shell, _: Size) {
    let mut empty = seed::demo();
    for board in &mut empty.boards {
        board.1.clear();
        board.2.clear();
    }
    empty.conversations.clear();
    empty.overlays.clear();
    feed(shell, &empty);
    shell.open_href("/m/local/board");
}

/// One compact block with its one action, centred in the board area.
fn board_empty(shell: &Shell, size: Size) {
    let w = shell.window();
    assert_eq!(w.get_board().state, BoardState::Empty);
    let line = element(
        shell,
        "No tasks to show on this machine",
        AccessibleRole::Text,
        size,
    );
    let home = button(shell, "Back to Home", 44., size.1 as f32);
    assert_eq!(home.size().height, 24.);
    assert!(home.absolute_position().y > line.absolute_position().y);
    let main_x = w.get_laid_out_sidebar();
    let centre = line.absolute_position().x + line.size().width / 2.;
    let main_centre = main_x + w.get_laid_out_conversation() / 2.;
    assert!(
        (centre - main_centre).abs() <= 2.,
        "centred at {centre}, not {main_centre}"
    );
}

/// The phone's Home, then its first Needs you line: the task's Conversation on the
/// same stack page.
fn open_phone_conversation(shell: &Shell, size: Size) {
    seeded(shell, size);
    let line = element(shell, &first_need(shell), AccessibleRole::Button, size);
    click(shell, &line);
}

/// The Conversation at 390 x 844 in the touch layout: one 56 px title band (Menu, Back
/// through the history, the title, Work panel and Task actions) and no tab strip, the
/// composer 12 px inside each side and the bottom with its team head, 44 px buttons and
/// choice rows at least 44 px tall.
fn phone_conversation(shell: &Shell, size: Size) {
    let w = shell.window();
    assert!(w.get_phone() && w.get_touch_layout());
    assert_eq!(w.get_top_page(), KitPane::Conversation);
    assert_eq!(w.get_page(), ShellPage::Conversation);
    assert_eq!(shell.href(), "/m/local/t/t3");
    assert_eq!(w.get_conversation().state, ConvState::Ready);
    assert!(!w.get_page_switching(), "the page switch has finished");
    for label in ["Menu", "Back", "Work panel", "Task actions"] {
        assert_eq!(
            button(shell, label, 0., 56.).size().height,
            44.,
            "{label} in the title band"
        );
    }
    assert!(
        ElementHandle::find_by_accessible_label(w, "New tab")
            .all(|item| item.size().width == 0. || item.size().height == 0.),
        "the phone frame has no tab strip"
    );
    // While the question waits the dock is the folded composer.
    let (composer, folded) = dock(shell, size);
    assert!(folded, "the composer is folded while the question waits");
    let at = composer.absolute_position();
    // The phone dock keeps the 16 px conversation gutter at each side.
    assert_eq!((at.x, composer.size().width), (16., 358.));
    assert_eq!(at.y + composer.size().height, size.1 as f32 - 12.);
    let open = button(
        shell,
        "Send a separate message to the coordinator",
        at.y,
        at.y + composer.size().height,
    );
    assert!(open.size().height >= 44., "the touch open line");
    let answer = button(shell, "Send answer", 56., at.y);
    assert_eq!(answer.size().height, 44., "the touch button");
    let options: Vec<_> =
        ElementHandle::find_by_accessible_label(w, "Keep them in the tasks table")
            .chain(ElementHandle::find_by_accessible_label(
                w,
                "Move them to an archive table",
            ))
            .chain(ElementHandle::find_by_accessible_label(
                w,
                "Decide after the release",
            ))
            .filter(|item| {
                item.accessible_role() == Some(AccessibleRole::RadioButton)
                    && item.size().height > 0.
                    && item.absolute_position().y >= 56.
                    && item.absolute_position().y + item.size().height <= at.y
            })
            .collect();
    assert!(!options.is_empty(), "the question's options are in view");
    for option in &options {
        assert!(
            option.size().height >= 44.,
            "an option row is {} px",
            option.size().height
        );
    }
    // The waiting question is said in the title band and in the folded composer's
    // status capsule.
    text_in_band(shell, "Waiting for your answer", 0., 56.);
    text_in_band(shell, CAPSULE_WAITING, at.y, size.1 as f32);
}

/// After the capture: the title band's Back returns to Home. Opened again from Home,
/// the conversation's Work panel opens the work panel as the stack's top page (the
/// webview's full-screen phone sheet) with its own Back in a 44 px target at the bar's
/// start and the placeholder; that Back returns to the same conversation with its
/// question. (The exiting page holds presses until its fade ends, so the work panel
/// round trip comes last.)
fn phone_conversation_back(shell: &Shell, size: Size) {
    let w = shell.window();
    click(shell, &button(shell, "Back", 0., 56.));
    assert_eq!(shell.href(), "/m/local");
    assert_eq!(w.get_page(), ShellPage::Home);
    click(
        shell,
        &element(shell, &first_need(shell), AccessibleRole::Button, size),
    );
    assert_eq!(shell.href(), "/m/local/t/t3");
    click(shell, &button(shell, "Work panel", 0., 56.));
    assert_eq!(w.get_top_page(), KitPane::Detail);
    assert_eq!(w.get_detail_presentation(), P::Page);
    assert!(!w.get_sheet_presented(), "the phone has no sheet");
    assert!(
        ElementHandle::find_by_accessible_label(w, WORK_PANEL_EMPTY)
            .any(|item| item.size().height > 0.),
        "the work panel page says that nothing is open in it"
    );
    // The page's own Back lies at the bar's start, over the title band's Menu and Back.
    let back = ElementHandle::find_by_accessible_label(w, "Back")
        .filter(|item| {
            item.accessible_role() == Some(AccessibleRole::Button)
                && item.size().width > 0.
                && item.size().height > 0.
                && item.absolute_position().y + item.size().height <= 56.
        })
        .min_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x))
        .expect("the work panel page's Back");
    assert!(
        back.size().height >= 44.,
        "the page's Back is a touch target"
    );
    click(shell, &back);
    assert_eq!(
        w.get_top_page(),
        KitPane::Conversation,
        "Back pops the work panel"
    );
    assert_eq!(w.get_detail_presentation(), P::Hidden);
    assert_eq!(shell.href(), "/m/local/t/t3");
    assert!(
        w.get_conversation().question.present,
        "the question still waits"
    );
    assert_eq!(
        button(shell, "Send answer", 56., size.1 as f32)
            .size()
            .height,
        44.
    );
}

fn phone_stack(shell: &Shell, _: Size) {
    let w = shell.window();
    assert!(w.get_phone() && w.get_touch_layout());
    assert_eq!(w.get_top_page(), KitPane::Inspector);
    assert_eq!(w.get_sidebar_presentation(), P::Page);
    assert_eq!(w.get_inspector_presentation(), P::Page);
    assert_eq!(w.get_laid_out_sidebar(), 0.);
    assert!(!w.get_sheet_presented());
    assert!(stack_back(shell).size().height >= 44.);
}

const SETTINGS: &str = "/settings/machine/local/orchestration";
const READ_ONLY: &str =
    "Settings are read-only in the native app for now. Change them in the Workspace web app.";

fn open_settings(shell: &Shell, size: Size) {
    seeded(shell, size);
    shell.open_href(SETTINGS);
}

/// The Defaults page in the settings frame (orch-shared.tsx `Shell`). The disabled
/// controls carry the read-only reason. Desktop: the Settings sidebar
/// (Back to workspace, Defaults current); the form is at most 920 px wide with 24 px
/// on each side and centred on the page column (forms.css `.set-in`); the row controls
/// end 8 px inside it (`.set-in .srow`) at pointer sizes. Phone: touch sizes, each control on the line below its
/// name at the row's start edge.
fn settings_defaults(shell: &Shell, size: Size) {
    let w = shell.window();
    assert_eq!(w.get_page(), ShellPage::Settings);
    assert_eq!(
        w.get_settings().state,
        workspace_slint_ui::SettingsState::Ready
    );
    let title = element(shell, "Defaults", AccessibleRole::Text, size);
    let apply = element(shell, "Apply preset", AccessibleRole::Button, size);
    let form_left = title.absolute_position().x;
    let main_x = w.get_laid_out_sidebar();
    assert_eq!(apply.accessible_description().as_deref(), Some(READ_ONLY));
    assert_eq!(
        apply.accessible_enabled(),
        Some(false),
        "Apply preset is read-only"
    );
    if size == PHONE {
        assert!(w.get_phone() && w.get_touch_layout());
        assert_eq!(apply.size().height, 44., "the touch button");
        assert!(
            (apply.absolute_position().x - (form_left + 8.)).abs() <= 0.5,
            "below its name"
        );
        return;
    }
    assert!(!w.get_touch_layout());
    let back = button(shell, "Back to workspace", 44., size.1 as f32);
    assert!(
        back.absolute_position().x < main_x,
        "the Settings sidebar replaces the workspace tree"
    );
    assert!(
        ElementHandle::find_by_accessible_label(w, "Defaults").any(|item| item.accessible_role()
            == Some(AccessibleRole::Button)
            && item.accessible_description().as_deref() == Some("Current page")),
        "Defaults is the current Settings page"
    );
    let main = w.get_laid_out_conversation();
    let controls_end = apply.absolute_position().x + apply.size().width;
    let form_right = controls_end + 8.;
    let form = form_right - form_left;
    assert!(
        form_left >= main_x + 24. - 0.5,
        "the form keeps 24 px from the column start"
    );
    assert!(
        form_right <= main_x + main - 24. + 0.5,
        "the form keeps 24 px from the column end"
    );
    assert!(
        form <= 920. + 0.5,
        "the form is at most 920 px wide, not {form}"
    );
    if size == LARGE {
        assert!(
            (form - 920.).abs() <= 0.5,
            "a wide column holds the full 920 px form"
        );
        let left = form_left - main_x;
        let right = main_x + main - form_right;
        // Centred on the whole column, the scroll track drawn beside it.
        assert!((left - right).abs() <= 0.5, "centred: {left} and {right}");
    }
    if size == SMALL {
        return;
    }
    // 800 px reaches the Coordinator's model; 1080 px its first segmented rows and the
    // switch. The page scrolls for the rest.
    let model = element(
        shell,
        "Main model: Claude Opus 4.1",
        AccessibleRole::Combobox,
        size,
    );
    assert_eq!(
        (model.size().width, model.size().height),
        (240., 32.),
        "the pointer pick"
    );
    let end = model.absolute_position().x + model.size().width;
    assert!(
        (end - controls_end).abs() <= 0.5,
        "the model pick ends at {end}, not {controls_end}"
    );
    if size != LARGE {
        return;
    }
    for group in ["Effort", "Auto routing for new tasks"] {
        let radio = element(shell, group, AccessibleRole::RadioGroup, size);
        let end = radio.absolute_position().x + radio.size().width;
        assert!(
            (end - controls_end).abs() <= 0.5,
            "{group} ends at {end}, not {controls_end}"
        );
        assert_eq!(
            radio.accessible_enabled(),
            Some(false),
            "{group} is read-only"
        );
    }
    // The levels of its ranges in Coordinator models; settings-page segments are 28 px
    // in the 32 px track (forms.css `.set-main .seg`).
    for option in ["Medium", "High", "Max"] {
        let segment = element(shell, option, AccessibleRole::RadioButton, size);
        assert_eq!(
            segment.size().height,
            28.,
            "{option} is a pointer settings segment"
        );
    }
    {
        let escalation = element(
            shell,
            "Adaptive escalation for new tasks",
            AccessibleRole::Switch,
            size,
        );
        let end = escalation.absolute_position().x + escalation.size().width;
        assert!(
            (end - controls_end).abs() <= 0.5,
            "the switch ends at the controls' edge"
        );
    }
}

fn open_failed_settings(shell: &Shell, _: Size) {
    let mut unread = seed::demo();
    unread.settings = None;
    feed(shell, &unread);
    shell.accept(&workspace_client_core::bootstrap::Event::Settings(Err(
        workspace_client_core::client::ClientError::Refused {
            code: "no_settings".into(),
            message: "Settings time unavailable.".into(),
        },
    )));
    shell.open_href(SETTINGS);
}

/// A failed read: one compact block with the reason and Try again, under the title.
fn settings_failed(shell: &Shell, size: Size) {
    let w = shell.window();
    assert_eq!(
        w.get_settings().state,
        workspace_slint_ui::SettingsState::Failed
    );
    let title = element(shell, "Defaults", AccessibleRole::Text, size);
    let line = element(
        shell,
        "The machine's settings could not be read. Settings time unavailable.",
        AccessibleRole::Text,
        size,
    );
    let retry = button(shell, "Try again", 44., size.1 as f32);
    assert!(line.absolute_position().y > title.absolute_position().y);
    assert!(retry.absolute_position().y > line.absolute_position().y);
    assert!(
        ElementHandle::find_by_accessible_label(w, "Main model: ")
            .all(|item| item.size().width == 0. || item.size().height == 0.),
        "no controls without values"
    );
}
