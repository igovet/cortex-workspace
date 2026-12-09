//! No-paid regression using the pinned CBM executable from a staged package
//! and the real native host, with deterministic ACP peers.

use super::{call, close, scratch, Project};
use cortex_engine::environment::{CodexLauncher, EngineKind};
use serde_json::{json, Value};
use std::{path::PathBuf, time::Duration};
use workspace_service::{
    native_routes::{ConfiguredRoutes, RouteEnvironment},
    native_runtime::NativeRoutes,
    native_sessions::{NativeHost, SessionRole},
};

pub(super) fn run() {
    let cbm = PathBuf::from(
        std::env::var_os("CORTEX_TEST_BUNDLED_CBM").expect("absolute staged CBM executable"),
    );
    assert!(cbm.is_absolute() && cbm.is_file());
    let runtime_parent = PathBuf::from(
        std::env::var_os("CORTEX_TEST_CBM_RUNTIME_PARENT")
            .expect("short absolute parent for the fixture's private runtime directory"),
    );
    assert!(runtime_parent.is_absolute());
    let runtime = Project::new_at(&runtime_parent, "r");
    // Set before starting the runtime. Only this test process and its own peers
    // use this private directory.
    std::env::set_var("XDG_RUNTIME_DIR", &runtime.0);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        tokio::time::timeout(Duration::from_secs(90), exercise(cbm, &runtime))
            .await
            .expect("bundled MCP restart regression exceeded deadline");
    });
}

async fn exercise(cbm: PathBuf, runtime: &Project) {
    let scratch = scratch::scratch_parent();
    let package = Project::new_at(&scratch, "bundled-mcp-package");
    let channel = workspace_protocol::channel::current();
    let services = package.0.join("usr/bin");
    let installed_mcp = package
        .0
        .join("usr/lib")
        .join(channel.package.as_str())
        .join("engines/mcp");
    std::fs::create_dir_all(&services).unwrap();
    std::fs::create_dir_all(&installed_mcp).unwrap();
    std::fs::copy(&cbm, installed_mcp.join("codebase-memory-mcp")).unwrap();
    let config = Project::new_at(&scratch, "bundled-mcp-config");
    let routes = ConfiguredRoutes {
        environment: RouteEnvironment {
            home: config.0.clone(),
            config: config.0.clone(),
            state: config.0.clone(),
            routing_override: None,
        },
        relay: services.join(channel.service_binary.as_str()),
    };

    for engine in [EngineKind::OpenCode, EngineKind::Codex] {
        let project = Project::new_at(
            &scratch,
            "bundled-mcp-long-checkout-for-private-daemon-endpoint-regression",
        );
        assert!(project.0.as_os_str().len() >= 68);
        std::fs::write(project.0.join("work.txt"), "fixture").unwrap();
        let open = || {
            let registry = routes.mcp_registry_for(&project.0).unwrap();
            let key = project.key();
            tokio::task::spawn_blocking(move || NativeHost::open_with_mcp(key, registry))
        };
        let mut host = open().await.unwrap().unwrap();
        let owner = host
            .create(
                "mcp".into(),
                "Bundled MCP discovery fixture".into(),
                "owner".into(),
            )
            .await
            .unwrap();
        let coordinator = host
            .dispatch(
                "mcp".into(),
                owner.clone(),
                SessionRole::Coordinator,
                project.route(),
            )
            .await
            .unwrap();
        let plan = json!({"tasks":[{
            "id":"work","role":"general","objective":"Inspect the fixture before changing work.txt",
            "dependencies":[],"scope":["work.txt"],"model":"auto"
        }],"verification":[["/usr/bin/cmp","/dev/null","/dev/null"]]});
        assert_eq!(
            coordinator
                .prompt(&call(
                    "plan_submit",
                    json!({"request_key":"plan","plan":plan})
                ))
                .await
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        coordinator.shutdown().await.unwrap();

        let mut assignments = Vec::new();
        for restart in [false, true] {
            if restart {
                close(host).await;
                host = open().await.unwrap().unwrap();
            }
            let assignment = tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    let step = host.advance("mcp".into(), owner.clone()).await.unwrap();
                    assert_eq!(step["state"], "EXECUTING", "{step}");
                    if let Some(assignment) = step["assignments"][0]["assignment_ref"].as_str() {
                        break assignment.to_owned();
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .expect("runtime did not issue a worker assignment");
            let mut route = match engine {
                EngineKind::OpenCode => project.native_writer_route(),
                _ => project.route(),
            };
            if engine == EngineKind::Codex {
                let fixture = std::env::current_exe().unwrap();
                route.launch.codex_launcher = Some(CodexLauncher::new(move || Ok(fixture.clone())));
            }
            route.deadline = Duration::from_secs(15);
            let worker = host
                .dispatch(
                    "mcp".into(),
                    owner.clone(),
                    SessionRole::Worker {
                        assignment: assignment.clone(),
                    },
                    route,
                )
                .await
                .unwrap();
            let started_in_private_runtime = std::fs::read_dir(&runtime.0).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b"cortex-cbm-")
            });
            let turn = worker.prompt("bundled-mcp-catalogue").await;
            worker.shutdown().await.unwrap();
            assert!(started_in_private_runtime, "{engine:?} restart={restart}");
            assert_eq!(
                turn.unwrap_or_else(|error| panic!("{engine:?} restart={restart}: {error}"))
                    .stop_reason,
                "end_turn",
                "{engine:?} restart={restart}"
            );
            assignments.push(assignment);
        }
        assert_ne!(assignments[0], assignments[1]);
        let store = project.store();
        store.read(|db| {
            let mut rows = db.prepare(
                "SELECT c.assignment_id,c.channel_id,e.payload_json,r.result_json
                 FROM trusted_channels c
                 JOIN runtime_events e ON e.task_id=c.task_id AND
                    json_extract(e.payload_json,'$.channel_id')=c.channel_id
                 JOIN runtime_requests r ON r.task_id=c.task_id AND r.actor=c.channel_id
                 WHERE c.task_id='mcp' AND c.role='worker' AND e.type='NATIVE_EXTERNAL_MCP_OFFERED'
                    AND r.operation='external_call' AND r.request_key='external:[\"codebase-memory-mcp\",3]'
                 ORDER BY e.id",
            )?;
            let evidence = rows.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?, r.get::<_, String>(3)?))
            })?.collect::<Result<Vec<_>, _>>()?;
            assert_eq!(evidence.len(), 2, "{engine:?}");
            assert_ne!(evidence[0].1, evidence[1].1);
            for ((assignment, _, offer, receipt), expected) in evidence.into_iter().zip(&assignments) {
                assert_eq!(&assignment, expected);
                let offer: Value = serde_json::from_str(&offer)?;
                assert!(offer["servers"].as_array().unwrap().iter().any(|entry| {
                    entry["server"] == "codebase-memory-mcp"
                        && entry["tools"].as_u64().is_some_and(|count| count > 0)
                }));
                let receipt: Value = serde_json::from_str(&receipt)?;
                assert_eq!(receipt["complete"], true);
                assert_eq!(receipt["receipt"]["id"], 3);
                assert!(receipt["receipt"].get("error").is_none());
                assert_ne!(receipt["receipt"]["result"]["isError"], true);
            }
            Ok(())
        }).unwrap();
        drop(store);
        close(host).await;
        assert_eq!(std::fs::read_dir(&runtime.0).unwrap().count(), 0);
        println!("{engine:?}: two distinct worker assignments and channel-bound CBM calls across native host restart");
    }
}
