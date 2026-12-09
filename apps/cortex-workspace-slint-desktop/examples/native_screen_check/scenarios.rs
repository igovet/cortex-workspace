//! Register a screen/state here with its applicable sizes and one setup callback.
//! The callback drives the same application shell on both backends. Return a
//! separate assertion callback for geometry that needs to settle after input.

use cortex_workspace_slint_desktop::shell::{
    Shell, ShellOptions, ShellStorage,
    client::{ClientIndex, unseen_key},
    seed::{self, Seed},
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use slint::{
    ComponentHandle, LogicalPosition, Model,
    platform::{PointerEventButton, WindowEvent},
};
use workspace_slint_ui::{KitPane, KitPanePresentation as P, ShellBand, ShellPage, Typography};

pub type Size = (u32, u32);
const SMALL: Size = (960, 540);
const MEDIUM: Size = (1280, 800);
const LARGE: Size = (1920, 1080);
const PHONE: Size = (390, 844);
const ALL: &[Size] = &[SMALL, MEDIUM, LARGE, PHONE];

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
        screen: "inspector",
        state: "phone-stack",
        sizes: &[PHONE],
        setup: open_inspector,
        check: phone_stack,
        idle_at: None,
        after_capture: Some(inspector_back),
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
        if self.dark { "dark" } else { "light" }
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

fn check_title_band(shell: &Shell, size: Size) {
    let w = shell.window();
    let width = size.0 as f32;
    let maximize = if w.get_window_maximized() {
        "Restore"
    } else {
        "Maximize"
    };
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

fn stack_back(shell: &Shell) -> ElementHandle {
    button(shell, "Back", 44., 100.)
}

fn open_sidebar(shell: &Shell, size: Size) {
    let mut changed = seed::demo();
    changed.boards[0].1[0] = seed::task("t1", "alpha", "Fix the login form", "needs_you", None);
    feed(shell, &changed);
    if size == PHONE {
        click(shell, &stack_back(shell));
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
    let row = |label| button(shell, label, 44., height as f32);
    let alpha = row("Alpha");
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
    assert_eq!(nested.size().height, if size == PHONE { 52. } else { 30. });
    if size != PHONE {
        assert!(row("Beta").absolute_position().y > ys[3]);
    }
}

fn sidebar_after_capture(shell: &Shell, size: Size) {
    if size == PHONE {
        shell.window().window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(200., 700.),
            delta_x: 0.,
            delta_y: -300.,
        });
        button(shell, "Beta", 44., size.1 as f32);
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
    let (top, bottom) = if size == PHONE {
        (44., size.1 as f32)
    } else {
        (0., 44.)
    };
    let inspector = button(shell, "Inspector", top, bottom);
    assert_eq!(
        inspector.size().height,
        if size == PHONE { 44. } else { 28. }
    );
    click(shell, &inspector);
}

fn open_all(shell: &Shell, size: Size) {
    open_inspector(shell, size);
    click(shell, &button(shell, "Work panel", 0., 44.));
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
