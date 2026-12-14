//! The Orchestration settings' Defaults page on Slint's testing backend: opening it by
//! its address, the seeded values on each control by accessible label, every control
//! off with the read-only reason (a press or the default action changes nothing), the
//! read asked once when the page is first on view, and a failed read with Try again.

use super::*;
use i_slint_backend_testing::{
    init_no_event_loop, mock_elapsed_time, AccessibleRole, ElementHandle,
};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::LogicalPosition;
use std::cell::Cell;
use workspace_client_core::client::ClientError;
use workspace_slint_ui::SettingsState;

thread_local! {
    static PLATFORM: () = init_no_event_loop();
}

const ADDRESS: &str = "/settings/machine/local/orchestration";

fn advance(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn shell(width: f32, height: f32, seed: &seed::Seed) -> Shell {
    PLATFORM.with(|_| ());
    let shell = Shell::new(
        ShellOptions {
            size: Some((width, height)),
            startup: false,
            ..ShellOptions::default()
        },
        ShellStorage::memory(),
    );
    shell.window().show().unwrap();
    for event in seed.events() {
        shell.accept(&event);
    }
    advance(0);
    shell
}

/// Counts the settings reads the shell asks the app for.
fn recorder(shell: &Shell) -> Rc<Cell<u32>> {
    let reads = Rc::new(Cell::new(0));
    let count = reads.clone();
    shell.on_settings_wanted(move || {
        count.set(count.get() + 1);
        true
    });
    reads
}

/// The laid-out (non-empty, inside the window) elements named `label` with `role`.
fn shown(shell: &Shell, label: &str, role: AccessibleRole) -> Vec<ElementHandle> {
    let size = shell.window().window().size();
    ElementHandle::find_by_accessible_label(shell.window(), label)
        .filter(|element| {
            let at = element.absolute_position();
            let extent = element.size();
            element.accessible_role() == Some(role)
                && extent.width > 0.
                && extent.height > 0.
                && at.x >= 0.
                && at.y >= 0.
                && at.x + extent.width <= size.width as f32 + 0.5
                && at.y + extent.height <= size.height as f32 + 0.5
        })
        .collect()
}

fn one(shell: &Shell, label: &str, role: AccessibleRole) -> ElementHandle {
    let found = shown(shell, label, role);
    assert_eq!(found.len(), 1, "one laid-out {role:?} {label:?}");
    found.into_iter().next().unwrap()
}

fn click(shell: &Shell, element: &ElementHandle) {
    let at = element.absolute_position();
    let size = element.size();
    let position = LogicalPosition::new(at.x + size.width / 2., at.y + size.height / 2.);
    let button = PointerEventButton::Left;
    let window = shell.window().window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    advance(0);
}

fn checked(shell: &Shell, label: &str) -> bool {
    one(shell, label, AccessibleRole::RadioButton).accessible_checked() == Some(true)
}

#[test]
fn the_defaults_page_shows_the_seeded_values_on_read_only_controls() {
    // A 1920 x 2400 window keeps every group of the page inside it (each row also says
    // why its control is off).
    let shell = shell(1920., 2400., &seed::demo());
    let reads = recorder(&shell);
    shell.open_href(ADDRESS);
    advance(50);
    assert_eq!(shell.window().get_page(), ShellPage::Settings);
    assert_eq!(reads.get(), 0, "settings already read are not read again");

    one(&shell, settings::TITLE, AccessibleRole::Text);
    // Connected, the webview shows no status lane (orch-shared.tsx `Shell` lists only
    // offline, remote and scope items): the read-only reason stays on each control and
    // reads under each row's description (settings-kit.tsx `Srow` reason slot).
    reasons_only_in_rows(&shell);
    for heading in ["Default preset", "Coordinator", "Language", "New tasks"] {
        one(&shell, heading, AccessibleRole::Text);
    }
    // A chosen coordinator: no Needs attention group.
    assert!(shown(&shell, "Needs attention", AccessibleRole::Text).is_empty());
    for (label, why) in [
        ("Save to profile", settings::READ_ONLY),
        ("Save as new…", settings::READ_ONLY),
        ("Apply preset", settings::READ_ONLY),
        ("Reset to default…", settings::READ_ONLY),
    ] {
        let button = one(&shell, label, AccessibleRole::Button);
        assert_eq!(button.accessible_enabled(), Some(false), "{label} is off");
        assert_eq!(
            button.accessible_description().as_deref(),
            Some(why),
            "{label} says why"
        );
    }
    // The Settings sidebar (SettingsNav): Back to workspace, its own tree with Defaults
    // current, and the anchored foot.
    let back = one(&shell, "Back to workspace", AccessibleRole::Button);
    assert!(back.absolute_position().x < 272. && back.absolute_position().y < 100.);
    for label in [
        "Appearance",
        "All machines",
        "Overview",
        "Orchestration",
        "Coordinator models",
        "Remote access",
    ] {
        let link = one(&shell, label, AccessibleRole::Button);
        assert!(
            link.absolute_position().x < 272.,
            "{label} is in the sidebar"
        );
    }
    let defaults = ElementHandle::find_by_accessible_label(shell.window(), "Defaults")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .expect("the Defaults link");
    assert_eq!(
        defaults.accessible_description().as_deref(),
        Some("Current page")
    );
    assert!(
        shown(&shell, "Inbox", AccessibleRole::Button).is_empty(),
        "not the workspace tree"
    );
    click(&shell, &back);
    assert_eq!(shell.href(), "/m/local");
    shell.open_href(ADDRESS);
    advance(50);

    let model = one(
        &shell,
        "Main model: Claude Opus 4.1",
        AccessibleRole::Combobox,
    );
    assert_eq!(model.accessible_value().as_deref(), Some("Claude Opus 4.1"));
    assert_eq!(model.accessible_enabled(), Some(false));
    assert_eq!(
        model.accessible_description().as_deref(),
        Some(settings::READ_ONLY)
    );

    // The levels of its ranges in Coordinator models (Frontier high to max, Deep
    // medium to high).
    assert!(shown(&shell, "Low", AccessibleRole::RadioButton).is_empty());
    for (group, current, others) in [
        ("Effort", "High", &["Medium", "Max"][..]),
        (
            "Auto routing for new tasks",
            "Balanced",
            &["Off", "Fast", "Quality"][..],
        ),
        ("Language", "Automatic", &["English", "Russian"][..]),
        ("Access mode", "Guarded", &["Development", "Auto"][..]),
        ("Default checkout", "Worktree", &["Project folder"][..]),
    ] {
        let radio = one(&shell, group, AccessibleRole::RadioGroup);
        assert_eq!(radio.accessible_enabled(), Some(false), "{group} is off");
        assert_eq!(
            radio.accessible_description().as_deref(),
            Some(settings::READ_ONLY)
        );
        assert!(
            checked(&shell, current),
            "{group}: {current} is the saved value"
        );
        for other in others {
            assert!(
                !checked(&shell, other),
                "{group}: {other} is not the saved value"
            );
        }
    }

    let escalation = one(
        &shell,
        "Adaptive escalation for new tasks",
        AccessibleRole::Switch,
    );
    assert_eq!(escalation.accessible_checked(), Some(true));
    assert_eq!(escalation.accessible_enabled(), Some(false));

    let edit = one(&shell, "Edit", AccessibleRole::Button);
    assert_eq!(edit.accessible_enabled(), Some(false));
    assert_eq!(
        edit.accessible_description().as_deref(),
        Some("This page is not in the native app yet.")
    );

    // An off control keeps its value under a press and its default action.
    click(&shell, &one(&shell, "Russian", AccessibleRole::RadioButton));
    one(&shell, "Medium", AccessibleRole::RadioButton).invoke_accessible_default_action();
    escalation.invoke_accessible_default_action();
    click(&shell, &escalation);
    advance(50);
    assert!(checked(&shell, "Automatic") && !checked(&shell, "Russian"));
    assert!(checked(&shell, "High") && !checked(&shell, "Medium"));

    // Status: bound to the saved coordinator (`coordinatorResolution`).
    one(
        &shell,
        "Bound to Claude · Claude Opus 4.1",
        AccessibleRole::Text,
    );
    assert_eq!(
        one(
            &shell,
            "Adaptive escalation for new tasks",
            AccessibleRole::Switch
        )
        .accessible_checked(),
        Some(true)
    );
}

#[test]
fn the_page_reads_the_settings_once_when_first_on_view_and_tries_again_after_a_failure() {
    let mut demo = seed::demo();
    demo.settings = None;
    let shell = shell(1280., 800., &demo);
    let reads = recorder(&shell);
    assert_eq!(reads.get(), 0, "nothing is read before the page is on view");

    shell.open_href(ADDRESS);
    advance(50);
    assert_eq!(reads.get(), 1);
    assert_eq!(shell.window().get_settings().state, SettingsState::Loading);
    shell.accept(&Event::MachineReadsFinished {
        registry_read: true,
    });
    assert_eq!(reads.get(), 1, "a read that is out is not asked again");

    shell.accept(&Event::Settings(Err(ClientError::Refused {
        code: "no_settings".into(),
        message: "Settings time unavailable.".into(),
    })));
    advance(50);
    assert_eq!(shell.window().get_settings().state, SettingsState::Failed);
    let failure = format!("{} Settings time unavailable.", settings::FAILED);
    assert!(
        !shown(&shell, &failure, AccessibleRole::Text).is_empty(),
        "the failure is said"
    );
    assert!(shown(&shell, "Main model: ", AccessibleRole::Combobox).is_empty());

    let retry = one(&shell, "Try again", AccessibleRole::Button);
    click(&shell, &retry);
    assert_eq!(reads.get(), 2, "Try again reads once more");
    assert_eq!(shell.window().get_settings().state, SettingsState::Loading);

    shell.accept(&Event::Settings(Ok(seed::settings_reply())));
    advance(50);
    assert_eq!(shell.window().get_settings().state, SettingsState::Ready);
    one(
        &shell,
        "Main model: Claude Opus 4.1",
        AccessibleRole::Combobox,
    );

    // Leaving and coming back keeps the values read on this connection.
    shell.open_href("/m/local");
    advance(50);
    shell.open_href(ADDRESS);
    advance(50);
    assert_eq!(reads.get(), 2);
    assert_eq!(shell.window().get_settings().state, SettingsState::Ready);
}

/// Offline, the read values stay with the webview's offline status lane above the page
/// and its reason on every control; back online, the page reads them again.
#[test]
fn offline_values_show_the_status_lane_and_a_new_connection_reads_again() {
    let demo = seed::demo();
    let shell = shell(1920., 1800., &demo);
    let reads = recorder(&shell);
    shell.open_href(ADDRESS);
    advance(50);
    for event in demo.offline() {
        shell.accept(&event);
    }
    advance(50);
    let status = settings::offline_status("This computer");
    let lane = one(&shell, &status, AccessibleRole::Text);
    let title = one(&shell, settings::TITLE, AccessibleRole::Text);
    assert!(
        lane.absolute_position().y < title.absolute_position().y,
        "the lane is above the page"
    );
    assert_eq!(
        lane.absolute_position().x,
        272.,
        "the lane spans the page column"
    );
    let save = one(&shell, "Save as new…", AccessibleRole::Button);
    assert_eq!(save.accessible_enabled(), Some(false));
    let reason = settings::offline_reason("This computer");
    assert_eq!(
        save.accessible_description().as_deref(),
        Some(reason.as_str())
    );
    assert_eq!(reads.get(), 0, "nothing is read while offline");

    shell.accept(&demo.events()[0]);
    shell.accept(&Event::MachineReadsStarted {
        new_connection: true,
    });
    advance(50);
    assert_eq!(
        reads.get(),
        1,
        "the new connection reads the settings again"
    );
    assert_eq!(shell.window().get_settings().state, SettingsState::Loading);
    assert!(shown(&shell, &status, AccessibleRole::Text).is_empty());
    shell.accept(&Event::Settings(Ok(seed::settings_reply())));
    advance(50);
    assert_eq!(shell.window().get_settings().state, SettingsState::Ready);
    assert!(
        shown(&shell, &status, AccessibleRole::Text).is_empty(),
        "connected: no lane"
    );
}

/// With nothing chosen for new tasks the page opens with Needs attention and the
/// Coordinator group ends with the Status row (orch-defaults.tsx).
#[test]
fn an_unbound_coordinator_needs_attention() {
    let mut demo = seed::demo();
    demo.settings = None;
    let shell = shell(1920., 1800., &demo);
    shell.open_href(ADDRESS);
    advance(50);
    let mut reply = seed::settings_reply();
    let defaults = &mut reply["config"]["surfaces"]["user_defaults"];
    defaults["coordinator"] = serde_json::Value::Null;
    defaults["autoCoordinator"] = serde_json::Value::Null;
    defaults["routeDefault"] = serde_json::Value::Null;
    shell.accept(&Event::Settings(Ok(reply)));
    advance(50);
    let needs = one(&shell, "Needs attention", AccessibleRole::Text);
    let preset = one(&shell, "Default preset", AccessibleRole::Text);
    assert!(
        needs.absolute_position().y < preset.absolute_position().y,
        "Needs attention comes first"
    );
    one(
        &shell,
        "Coordinator not bound: No coordinator is chosen.",
        AccessibleRole::Text,
    );
    one(&shell, "Status", AccessibleRole::Text);
    assert!(shown(&shell, "Main model: ", AccessibleRole::Combobox).len() <= 1);
}

#[test]
fn other_settings_addresses_stay_placeholders() {
    let shell = shell(1280., 800., &seed::demo());
    for (address, page) in [
        (
            "/settings/machine/local/orchestration/defaults",
            ShellPage::Settings,
        ),
        (
            "/settings/machine/local/orchestration/routing",
            ShellPage::Placeholder,
        ),
        ("/settings/app/appearance", ShellPage::Placeholder),
    ] {
        shell.open_href(address);
        advance(50);
        assert_eq!(shell.window().get_page(), page, "{address}");
    }
}

/// The read-only reason shows only inside the groups' rows (under each row's
/// description), never as a lane above the page.
fn reasons_only_in_rows(shell: &Shell) {
    let preset = one(shell, "Default preset", AccessibleRole::Text);
    let reasons = shown(shell, settings::READ_ONLY, AccessibleRole::Text);
    assert!(
        !reasons.is_empty(),
        "the rows say why their controls are off"
    );
    for reason in reasons {
        assert!(
            reason.absolute_position().y > preset.absolute_position().y,
            "no connected-state lane"
        );
    }
}

/// The radio buttons of one segmented group (its options by label).
fn segments(shell: &Shell, labels: &[&str]) -> Vec<ElementHandle> {
    labels
        .iter()
        .map(|label| one(shell, label, AccessibleRole::RadioButton))
        .collect()
}

#[test]
fn the_desktop_page_keeps_the_pointer_sizes_with_controls_beside_their_names() {
    // Tall enough to show the Coordinator group under the lanes and Default preset.
    for (width, height) in [(1280., 1200.), (960., 1200.)] {
        let shell = shell(width, height, &seed::demo());
        shell.open_href(ADDRESS);
        advance(500);
        assert!(
            !shell.window().get_touch_layout(),
            "{width}: a pointer layout"
        );
        let title = one(&shell, settings::TITLE, AccessibleRole::Text);
        let model = one(
            &shell,
            "Main model: Claude Opus 4.1",
            AccessibleRole::Combobox,
        );
        // .srow .ctl beside the copy: the 240 px, 32 px pick ends the row 8 px inside the form.
        assert_eq!(
            (model.size().width, model.size().height),
            (240., 32.),
            "{width}: the pick"
        );
        assert!(
            model.absolute_position().x > title.absolute_position().x + 200.,
            "{width}: the control sits beside its name, not below it"
        );
        // Settings-page segments (forms.css `.set-main .seg`, `.seg.tall`): 28 px in the
        // 32 px track, each as wide as the widest.
        let effort_segments = segments(&shell, &["Medium", "High", "Max"]);
        for segment in &effort_segments {
            assert_eq!(segment.size().height, 28., "{width}: a pointer segment");
            assert!(
                (segment.size().width - effort_segments[0].size().width).abs() <= 0.5,
                "{width}: equal segments"
            );
        }
        let effort = one(&shell, "Effort", AccessibleRole::RadioGroup);
        let end = effort.absolute_position().x + effort.size().width;
        let model_end = model.absolute_position().x + model.size().width;
        assert!(
            (end - model_end).abs() <= 0.5,
            "{width}: every control ends at the same edge"
        );
    }
}

#[test]
fn the_phone_page_uses_the_touch_sizes_with_each_control_below_its_name() {
    // The phone frame at its 390 px width, tall enough to reach the Coordinator group.
    let shell = shell(390., 1700., &seed::demo());
    shell.open_href(ADDRESS);
    advance(500);
    let w = shell.window();
    assert!(w.get_phone() && w.get_touch_layout());
    assert_eq!(w.get_page(), ShellPage::Settings);
    let title = one(&shell, settings::TITLE, AccessibleRole::Text);
    // Connected, as on the desktop: no read-only lane; each control says why it is off.
    reasons_only_in_rows(&shell);
    // The 48 px touch field, below its name at the row's start edge (8 px inside the form).
    let model = one(
        &shell,
        "Main model: Claude Opus 4.1",
        AccessibleRole::Combobox,
    );
    assert_eq!((model.size().width, model.size().height), (240., 48.));
    assert_eq!(
        model.accessible_description().as_deref(),
        Some(settings::READ_ONLY)
    );
    assert!((model.absolute_position().x - (title.absolute_position().x + 8.)).abs() <= 0.5);
    // 44 px segments, each at least a 44 px square, side by side without overlap and
    // inside the window.
    let effort = segments(&shell, &["Medium", "High", "Max"]);
    for segment in &effort {
        assert_eq!(segment.size().height, 44., "a touch segment");
        assert!(segment.size().width >= 44., "a 44 px target");
    }
    for pair in effort.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        assert!(a.absolute_position().x + a.size().width <= b.absolute_position().x + 0.5);
    }
    let group = one(&shell, "Effort", AccessibleRole::RadioGroup);
    assert!(
        (group.absolute_position().x - model.absolute_position().x).abs() <= 0.5,
        "start edge"
    );
    assert!(group.absolute_position().y > model.absolute_position().y + model.size().height);
}
