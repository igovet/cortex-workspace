use super::*;
use serde_json::Value;
use slint::{platform::WindowEvent, Model};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    sync::Arc,
    time::Duration,
};
use tokio::{io::duplex, time::sleep};
use workspace_remote::{Host, HostConfig, LocalStream};

#[path = "../../../../crates/workspace-client-core/tests/fixtures/bootstrap.rs"]
mod fixture;

#[test]
fn android_back_closes_one_layer_and_keyboard_does_not_double_count_the_inset() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = PhoneWindow::new().unwrap();
    let phone = create(&ui, None, None);
    assert_eq!(ui.get_screen(), Screen::Unavailable);
    phone.borrow_mut().nav.root = Screen::Home;
    phone.borrow().render(&ui);
    ui.invoke_open_menu();
    ui.invoke_open_machines();
    assert!(ui.get_sheet() && ui.get_drawer());
    let back = |pressed| {
        let text = slint::platform::Key::Back.into();
        ui.window().dispatch_event(if pressed {
            WindowEvent::KeyPressed { text }
        } else {
            WindowEvent::KeyReleased { text }
        });
    };
    back(true);
    assert!(ui.get_sheet());
    back(false);
    assert!(!ui.get_sheet() && ui.get_drawer());
    back(true);
    back(false);
    assert!(!ui.get_drawer() && !ui.get_can_back());

    ui.window().set_size(slint::LogicalSize::new(390.0, 780.0));
    ui.set_top_inset(24.0);
    ui.set_bottom_inset(30.0);
    ui.set_keyboard_bottom(260.0);
    assert!((ui.get_usable_height() - 496.0).abs() < 1.0);
}

#[test]
fn keyboard_keeps_pairing_fields_and_actions_in_the_visible_area() {
    use i_slint_backend_testing::{AccessibleRole, ElementHandle};

    i_slint_backend_testing::init_no_event_loop();
    let ui = PhoneWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390.0, 780.0));
    ui.set_top_inset(24.0);
    ui.set_bottom_inset(30.0);
    ui.set_keyboard_bottom(260.0);
    ui.show().unwrap();

    for (screen, field, action) in [
        (Screen::Paste, "Pairing link", "Continue"),
        (
            Screen::Compare,
            "Name for this machine",
            "The fingerprints match",
        ),
    ] {
        ui.set_screen(screen);
        // The caption Text above a field carries the same words as the field's own
        // accessible label, so match the role instead of the first label hit.
        for (label, role) in [
            (field, AccessibleRole::TextInput),
            (action, AccessibleRole::Button),
        ] {
            let item = ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(role))
                .unwrap_or_else(|| panic!("missing {role:?} {label}"));
            let position = item.absolute_position();
            let size = item.size();
            assert!(size.height > 0.0, "{label} has no height");
            assert!(position.y >= 24.0, "{label} is above the safe area");
            assert!(
                position.y + size.height <= 520.0,
                "{label} overlaps the keyboard: {position:?} {size:?}"
            );
        }
    }
}

async fn reach(ui: &PhoneWindow, phone: &PhoneStateHandle, condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while !condition() {
            phone.borrow_mut().tick(ui);
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "phone did not reach expected state: screen={:?}, loading={}, issue={:?}, projects={}",
            ui.get_screen(),
            ui.get_loading(),
            ui.get_issue(),
            ui.get_projects().row_count()
        )
    });
}

#[tokio::test]
async fn pairing_waits_for_owner_then_loads_projects_and_reopens_from_private_storage() {
    i_slint_backend_testing::init_no_event_loop();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("phone");
    let mut peer = fixture::Peer::new();
    let refuse = Arc::new(AtomicBool::new(false));
    let mut host_config = HostConfig::new(
        dir.path().join("host"),
        "Fixture paired host",
        {
            let peer = peer.clone();
            move || {
                let peer = peer.clone();
                async move {
                    let (client, service) = duplex(8192);
                    tokio::spawn(async move { peer.run(service).await });
                    Ok(Box::new(client) as LocalStream)
                }
            }
        },
        {
            let refuse = Arc::clone(&refuse);
            move |method: &str, _: &Value| {
                method == "service.subscribe"
                    || method == "native.board.snapshot"
                    || (method == "projects.list" && !refuse.load(Ordering::Relaxed))
            }
        },
    );
    let bind = vec!["127.0.0.1:0".parse().unwrap()];
    host_config.default_relay = None;
    host_config.bind_addrs = bind.clone();
    let host = Host::start(host_config).await.unwrap();
    host.set_enabled(true).await.unwrap();
    let config = RemoteConfig::new(data.clone()).bind_addresses(bind);
    let ui = PhoneWindow::new().unwrap();
    let phone = create(&ui, Some(data.clone()), Some(config.clone()));

    reach(&ui, &phone, || ui.get_screen() == Screen::Connect).await;
    ui.invoke_camera();
    assert_eq!(ui.get_screen(), Screen::Camera);
    ui.invoke_paste();
    ui.invoke_pair("   ".into());
    assert_eq!(ui.get_screen(), Screen::Paste);
    assert!(ui.get_pairing_message().is_empty());
    ui.invoke_pair("bad link".into());
    assert_eq!(ui.get_pairing_message(), INVALID_LINK);
    assert!(peer.calls().is_empty());

    let offer = host.pairing_start().await.unwrap();
    ui.invoke_pair(offer.link.into());
    reach(&ui, &phone, || ui.get_screen() == Screen::Compare).await;
    let pending = host.status().pending.first().unwrap().clone();
    assert_eq!(ui.get_fingerprint(), pending.fingerprint);
    let first = phone.borrow().attempt.unwrap();
    ui.invoke_back();
    phone.borrow_mut().event(
        &ui,
        PairingEvent::Attempt {
            id: first,
            result: Ok(PairingState::WaitingForOwner),
        },
    );
    assert_eq!(ui.get_screen(), Screen::Connect);

    let offer = host.pairing_start().await.unwrap();
    ui.invoke_paste();
    ui.invoke_pair(offer.link.into());
    reach(&ui, &phone, || ui.get_screen() == Screen::Compare).await;
    let pending = host
        .status()
        .pending
        .iter()
        .find(|pending| pending.fingerprint == ui.get_fingerprint().as_str())
        .unwrap()
        .clone();
    ui.invoke_compare("Office".into());
    assert!(ui.get_waiting());
    assert!(peer.calls().is_empty());
    host.decide(&pending.request_id, true).unwrap();
    reach(&ui, &phone, || {
        ui.get_confirmed() && ui.get_screen() == Screen::Home
    })
    .await;
    assert_eq!(ui.get_projects().row_count(), 2);
    assert_eq!(ui.get_machines().row_data(0).unwrap().name, "Office");
    assert_eq!(
        ui.get_machines().row_data(0).unwrap().line,
        "Connected · direct"
    );
    assert!(ui.get_offline().is_empty());
    assert!(!ui.get_can_back());
    reach(&ui, &phone, || !ui.get_loading()).await;

    // A refused registry read is not an empty machine, and the next read can recover.
    refuse.store(true, Ordering::Relaxed);
    ui.invoke_retry();
    reach(&ui, &phone, || ui.get_issue() == HOME_ERROR).await;
    assert_eq!(ui.get_projects().row_count(), 2);
    refuse.store(false, Ordering::Relaxed);
    peer.change_projects();
    // Two pushes arriving before the refresh deadline share a single trailing read.
    {
        use workspace_client_core::{client::SubscriptionId, model::RefreshReason};
        let mut state = phone.borrow_mut();
        let home = state.home.as_mut().unwrap();
        assert!(home.subscribed);
        let machine = home.session.machine.clone();
        let connection_generation = home.generation.unwrap();
        let invalidate = || ClientEvent::Subscription {
            subscription: SubscriptionId(1),
            input: Box::new(StoreInput::Invalidate {
                scope: ReadScope::Machine(machine.clone()),
                connection_generation,
                reason: RefreshReason::Invalidated,
            }),
        };
        assert!(home.event(&ui, invalidate()));
        let due = home.refresh_after.unwrap();
        assert!(home.event(&ui, invalidate()));
        assert_eq!(home.refresh_after, Some(due));
        assert!(!home.attention_ready);
        home.refresh_after = Some(Instant::now());
    }
    reach(&ui, &phone, || {
        !ui.get_loading() && ui.get_projects().row_count() == 1
    })
    .await;
    assert_eq!(ui.get_projects().row_data(0).unwrap().name, "Changed");

    phone.borrow_mut().close_selected();
    tokio::time::timeout(Duration::from_secs(3), peer.wait_for_close())
        .await
        .expect("selected service stream did not close");
    drop(ui);
    drop(phone);

    let ui = PhoneWindow::new().unwrap();
    let phone = create(&ui, Some(data), Some(config));
    reach(&ui, &phone, || {
        ui.get_confirmed() && ui.get_screen() == Screen::Home
    })
    .await;
    assert_eq!(ui.get_projects().row_count(), 1);
    assert_eq!(ui.get_machines().row_data(0).unwrap().name, "Office");

    // Clear the fixture registry and refresh. Only an accepted reply confirms empty.
    reach(&ui, &phone, || !ui.get_loading()).await;
    peer.hold_boards(0);
    ui.invoke_retry();
    reach(&ui, &phone, || {
        !ui.get_loading() && ui.get_projects().row_count() == 0
    })
    .await;
    assert!(ui.get_confirmed());
    assert!(ui.get_issue().is_empty());

    drop(ui);
    drop(phone);
    host.shutdown().await;
}
