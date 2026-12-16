use cortex_engine::broker::Handler;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
#[ignore = "requires packaged Playwright, Chromium and Landlock"]
async fn contained_playwright_reads_a_local_page_in_restricted_execution() {
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let base_path = PathBuf::from(std::env::var_os("CORTEX_BROWSER_TEST_ROOT").unwrap())
        .join(format!("pw-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&base_path)
        .unwrap();
    let base = Scratch(base_path);
    let root = base.0.join("project");
    std::fs::create_dir(&root).unwrap();
    let home = base.0.join("home");
    std::fs::create_dir(&home).unwrap();
    let dir = PathBuf::from(std::env::var_os("CORTEX_TEST_BUNDLED_ENGINES").unwrap());
    let channel = Channel {
        profile: Some("worker-general".into()),
        ..worker()
    };
    let env = RouteEnvironment {
        home,
        config: base.0.join("config"),
        state: base.0.join("state"),
        routing_override: None,
    };
    let registry = Registry::load_project_bundle(&env, &root, Some(&dir))
        .unwrap()
        .for_route(&channel, true);
    let server = registry
        .servers
        .iter()
        .find(|s| s.name == "playwright" && s.built_in)
        .unwrap();
    let runtime_path = playwright_runtime(&root, &format!("pw-{}", std::process::id())).unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&runtime_path)
        .unwrap();
    let runtime = Scratch(runtime_path);
    let (launch, sandbox) = registry
        .prepare(
            server,
            resolve(&server.command).unwrap(),
            &channel,
            &root,
            &[],
            &runtime.0,
        )
        .unwrap();
    let mut grants = server.grants();
    grants.narrow(&channel).unwrap();
    let proxy = ExternalProxy::launch_contained(
        launch,
        Credentials::new(
            "ch_0123456789ab".into(),
            root.clone(),
            "fixture-credentials-0001".into(),
        )
        .unwrap(),
        Arc::new(IndexTestPort(channel)),
        grants,
        Arc::new(sandbox.unwrap()),
    )
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let page = tokio::spawn(async move {
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                if client.read(&mut buf).await.unwrap_or_default() > 0 {
                    let _=client.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<h1>Local browser fixture</h1>").await;
                }
            });
        }
    });
    let calls = async {
        proxy.handle(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}})).await.unwrap();
        proxy
            .handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await
            .unwrap();
        let tools = proxy
            .handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .await
            .unwrap()
            .unwrap();
        assert!(tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "browser_navigate"));
        for (id, name, args) in [
            (3, "browser_navigate", json!({"url":url})),
            (4, "browser_snapshot", json!({})),
            (5, "browser_close", json!({})),
        ] {
            let reply=proxy.handle(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).await.unwrap().unwrap();
            assert!(
                reply.get("error").is_none() && reply["result"]["isError"] != true,
                "{name}: {reply}"
            );
            if id == 4 {
                assert!(reply["result"]["content"]
                    .to_string()
                    .contains("Local browser fixture"));
            }
        }
    };
    let done = tokio::time::timeout(Duration::from_secs(40), calls).await;
    page.abort();
    proxy.shutdown().await.unwrap();
    done.unwrap();
}
