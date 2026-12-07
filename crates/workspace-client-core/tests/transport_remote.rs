#![cfg(all(unix, feature = "remote"))]

use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{duplex, AsyncReadExt};
use workspace_client::frames::{read_frame, write_frame};
use workspace_client_core::{
    client::{ClientEvent, ClientReply, ClientRequest, InboxError, WorkspaceClient},
    model::ConnectionState,
    transport::{
        MomentKind, MomentState, PairingController, PairingEvent, PairingInbox, PairingState,
        RemoteConfig,
    },
};
use workspace_remote::{Host, HostConfig, LocalStream};

const WAIT: Duration = Duration::from_secs(12);

async fn paired_event(
    inbox: &mut PairingInbox,
    accept: impl Fn(&PairingEvent) -> bool,
) -> PairingEvent {
    tokio::time::timeout(WAIT, async {
        loop {
            match inbox.try_recv() {
                Ok(event) if accept(&event) => return event,
                Ok(PairingEvent::Error(error)) => {
                    panic!("unexpected pairing error: {}", error.code)
                }
                Ok(_) => {}
                Err(InboxError::Empty) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(InboxError::Closed) => panic!("closed pairing worker"),
            }
        }
    })
    .await
    .expect("expected pairing event not received")
}

#[tokio::test]
async fn pair_on_loopback_compare_fingerprints_read_and_report_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let mut host_config = HostConfig::new(
        dir.path().join("host"),
        "Fixture machine",
        || async {
            let (client, mut service) = duplex(8192);
            tokio::spawn(async move {
                let Ok(request) = read_frame(&mut service).await else {
                    return;
                };
                let method = request["method"].as_str().unwrap();
                let response = match method {
                    "service.subscribe" | "notifications.subscribe" => json!({"subscribed":true}),
                    "projects.list" => json!([]),
                    "service.capabilities" => json!({"methods":["sidebar.read","terminal.open"]}),
                    _ => return,
                };
                let _ = write_frame(
                    &mut service,
                    &json!({
                        "jsonrpc":"2.0","id":request["id"],"result":response
                    }),
                )
                .await;
                if method == "notifications.subscribe" {
                    let _ = write_frame(&mut service, &json!({"jsonrpc":"2.0","method":"service.event","params":{
                    "type":"notification_moments","moments":[
                        {"kind":"question","title":"Fixture question","fingerprint":"ABCDEF01",
                         "target":{"kind":"question","project":"p","task":"t","decision":"q"}},
                        {"kind":"unknown","title":"Ignored","fingerprint":"ABCDEF02","target":{}}
                    ]
                }})).await;
                }
                if method.ends_with(".subscribe") {
                    let _ = service.read_u8().await;
                }
            });
            Ok(Box::new(client) as LocalStream)
        },
        |method: &str, _: &Value| {
            matches!(
                method,
                "service.subscribe"
                    | "projects.list"
                    | "service.capabilities"
                    | "notifications.subscribe"
            )
        },
    );
    host_config.default_relay = None;
    host_config.bind_addrs = vec!["127.0.0.1:0".parse().unwrap()];
    let host = Host::start(host_config).await.unwrap();
    host.set_enabled(true).await.unwrap();
    let config =
        RemoteConfig::new(dir.path().into()).bind_addresses(vec!["127.0.0.1:0".parse().unwrap()]);
    let (controller, mut inbox) =
        PairingController::start(config.clone(), "Fixture phone".into(), None).unwrap();

    let bad = controller.try_begin("not a pairing link".into()).unwrap();
    assert!(
        matches!(paired_event(&mut inbox, |e| matches!(e, PairingEvent::Attempt { id, result:Err(_)} if *id == bad)).await,
        PairingEvent::Attempt { result: Err(error), .. } if error.code == "invalid_link")
    );
    assert!(host.status().pending.is_empty());

    let offer = host.pairing_start().await.unwrap();
    let pairing = controller.try_begin(offer.link).unwrap();
    let PairingEvent::Attempt { result: Ok(PairingState::CompareFingerprint { fingerprint, .. }), .. } =
        paired_event(&mut inbox, |e| matches!(e, PairingEvent::Attempt { id, result: Ok(PairingState::CompareFingerprint { .. }) | Err(_) } if *id == pairing)).await
        else { panic!("pairing refused before comparison"); };
    let pending = host.status().pending.first().unwrap().clone();
    assert_eq!(fingerprint, pending.fingerprint);
    assert!(host.status().devices.is_empty());
    controller.try_cancel(bad).unwrap();
    controller
        .try_confirm(pairing, "Renamed fixture".into())
        .unwrap();
    let _ = paired_event(&mut inbox, |e| {
        matches!(e, PairingEvent::Attempt {
        id, result: Ok(PairingState::WaitingForOwner) } if *id == pairing)
    })
    .await;
    host.decide(&pending.request_id, true).unwrap();
    assert!(
        matches!(paired_event(&mut inbox, |e| matches!(e, PairingEvent::Attempt { id,
        result: Ok(PairingState::Paired(_)) | Err(_)} if *id == pairing)).await,
        PairingEvent::Attempt { result: Ok(PairingState::Paired(machine)), .. } if machine.name == "Renamed fixture")
    );

    let PairingEvent::Selected(Some(mut session)) =
        paired_event(&mut inbox, |e| matches!(e, PairingEvent::Selected(Some(_)))).await
    else {
        unreachable!();
    };
    assert_eq!(session.machine.as_str(), host.endpoint_id());
    let id = session
        .client
        .try_submit(ClientRequest::Capabilities {
            machine: session.machine.clone(),
        })
        .unwrap();
    let caps = tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(ClientEvent::Reply {
                request, result, ..
            }) = session.inbox.try_recv()
            {
                if request == id {
                    return result.unwrap();
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(caps, ClientReply::Capabilities(caps) if caps.methods.contains("sidebar.read") && !caps.methods.contains("terminal.open"))
    );

    controller
        .try_watch_moments(session.machine.clone(), true)
        .unwrap();
    let PairingEvent::Moments {
        inbox: mut moments, ..
    } = paired_event(&mut inbox, |e| matches!(e, PairingEvent::Moments { .. })).await
    else {
        unreachable!();
    };
    let snapshot = tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(MomentState::Snapshot(snapshot)) = moments.try_recv() {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].kind, MomentKind::Question);
    assert_eq!(snapshot[0].fingerprint, "abcdef01");

    host.revoke(&pending.device_id).unwrap();
    let reason = tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(ClientEvent::Connection { info, .. }) = session.inbox.try_recv() {
                if info.state == ConnectionState::Unavailable {
                    return info.reason;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        reason.as_deref(),
        Some("This phone is no longer paired with this machine. Pair it again on the machine.")
    );

    controller.try_forget(session.machine.clone()).unwrap();
    let _ = paired_event(&mut inbox, |e| matches!(e, PairingEvent::Selected(None))).await;
    assert!(matches!(paired_event(&mut inbox, |e| matches!(e, PairingEvent::Machines { active: None, machines } if machines.is_empty())).await,
        PairingEvent::Machines { .. }));
    controller.close();
    host.set_enabled(false).await.unwrap();
}
