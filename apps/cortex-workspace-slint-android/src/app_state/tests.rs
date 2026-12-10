use super::*;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::duplex,
    sync::mpsc,
    time::{sleep, timeout},
};
use workspace_client_core::{
    bootstrap::StartupState,
    diff::RowOp,
    model::{ConnectionState, MachineKind},
};
use workspace_remote::{Client, ClientConfig, Host, HostConfig, LocalStream};

#[path = "../../../../crates/workspace-client-core/tests/fixtures/bootstrap.rs"]
mod fixture;

const WAIT: Duration = Duration::from_secs(12);

#[tokio::test]
async fn empty_storage_does_not_connect_and_saved_pair_uses_the_loopback_tunnel() {
    timeout(WAIT, async {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("phone");
        let peer = fixture::Peer::new();
        let connections = Arc::new(AtomicUsize::new(0));
        let mut host_config = HostConfig::new(
            dir.path().join("host"),
            "Fixture paired host",
            {
                let peer = peer.clone();
                let connections = connections.clone();
                move || {
                    connections.fetch_add(1, Ordering::Relaxed);
                    let peer = peer.clone();
                    async move {
                        let (client, service) = duplex(8192);
                        tokio::spawn(async move { peer.run(service).await });
                        Ok(Box::new(client) as LocalStream)
                    }
                }
            },
            |method: &str, params: &Value| {
                matches!(
                    method,
                    "service.subscribe" | "projects.list" | "service.capabilities"
                ) || (method == "machine.call" && *params == json!({"op":"overview","params":{}}))
            },
        );
        host_config.default_relay = None;
        let bind = vec!["127.0.0.1:0".parse().unwrap()];
        host_config.bind_addrs = bind.clone();
        let host = Host::start(host_config).await.unwrap();
        host.set_enabled(true).await.unwrap();
        let config = RemoteConfig::new(data.clone()).bind_addresses(bind.clone());

        let (send, mut inbox) = mpsc::unbounded_channel();
        let app = start(config.clone(), move |event| send.send(event).unwrap()).unwrap();
        assert!(matches!(
            inbox.recv().await,
            Some(Event::State(StartupState::Unpaired))
        ));
        app.shutdown().unwrap();
        assert!(inbox.recv().await.is_none());
        assert_eq!(connections.load(Ordering::Relaxed), 0);
        assert!(peer.calls().is_empty());
        assert!(host.status().pending.is_empty());

        // Record an approved pairing using the real registry/credential writer.
        // Restart the app from disk, with no test-supplied machine or project ID.
        let mut pairing_config = ClientConfig::new(data.join("remote"));
        pairing_config.bind_addrs = bind;
        let registry = Client::new(pairing_config).unwrap();
        let offer = host.pairing_start().await.unwrap();
        let attempt = registry
            .pair_begin(&offer.link, "Fixture phone")
            .await
            .unwrap();
        let pending = loop {
            if let Some(pending) = host.status().pending.first() {
                break pending.clone();
            }
            sleep(Duration::from_millis(5)).await;
        };
        assert_eq!(attempt.fingerprint, pending.fingerprint);
        host.decide(&pending.request_id, true).unwrap();
        let saved = timeout(Duration::from_secs(4), attempt.finish())
            .await
            .expect("fixture pairing approval did not complete")
            .unwrap();
        assert_eq!(saved.machine_id, host.endpoint_id());
        drop(registry);
        assert!(peer.calls().is_empty());

        let (send, mut inbox) = mpsc::unbounded_channel();
        let caller = std::thread::current().id();
        let app = start(config, move |event| {
            assert_ne!(std::thread::current().id(), caller);
            send.send(event).unwrap();
        })
        .unwrap();
        let mut connected = false;
        let mut final_machine = None;
        let mut project_ids = Vec::new();
        loop {
            match inbox.recv().await.unwrap() {
                Event::State(StartupState::Connection(info)) => {
                    connected = info.state == ConnectionState::Connected;
                }
                Event::Machines(changes) => {
                    for change in changes.operations() {
                        match change {
                            RowOp::Insert { row, .. } | RowOp::Update { row, .. } => {
                                final_machine = Some(row.clone());
                            }
                            _ => panic!("unexpected machine membership change"),
                        }
                    }
                }
                Event::Projects(changes) => {
                    for change in changes.operations() {
                        let RowOp::Insert { row, .. } = change else {
                            panic!("unexpected project operation");
                        };
                        assert_eq!(row.machine_id.as_str(), saved.machine_id);
                        project_ids.push(row.id.as_str().to_owned());
                    }
                }
                Event::MachineReadsStarted { .. } => {}
                Event::MachineReadsFinished {
                    registry_read: true,
                } => break,
                _ => panic!("unexpected startup state, error or scoped read"),
            }
        }
        let machine = final_machine.unwrap();
        assert!(connected);
        assert_eq!(machine.kind, MachineKind::Remote);
        assert_eq!(machine.id.as_str(), saved.machine_id);
        assert_eq!(machine.name, "Fixture machine");
        assert_eq!(machine.facts.as_ref().unwrap().retention_days, Some(17));
        let capabilities = &machine.capabilities.as_ref().unwrap().methods;
        assert!(capabilities.contains("projects.list"));
        assert!(!capabilities.contains("terminal.open")); // Phone profile.
        project_ids.sort();
        assert_eq!(project_ids, ["fixture-project", "other-project"]);

        app.shutdown().unwrap();
        timeout(Duration::from_secs(3), peer.wait_for_close())
            .await
            .expect("paired service stream remained open after the app joined");
        assert!(inbox.recv().await.is_none());
        let calls = peer.calls();
        let method = |name| {
            calls
                .iter()
                .filter(|request| request["method"] == name)
                .count()
        };
        assert_eq!(method("service.subscribe"), 1);
        assert_eq!(method("service.capabilities"), 1);
        assert_eq!(method("projects.list"), 2);
        assert_eq!(method("machine.call"), 1);
        assert_eq!(calls.len(), 5);
        assert_eq!(connections.load(Ordering::Relaxed), 5);
        host.shutdown().await;
    })
    .await
    .expect("phone startup, pairing and shutdown timed out");
}
