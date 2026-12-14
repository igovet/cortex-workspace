use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicU64;

const AT: f64 = 1796817600.0; // 2026-12-09 12:00:00 UTC
const KEY: &str = "ok_live_fixture_one";
const OTHER: &str = "ok_live_fixture_two";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "cortex-openkodo-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        private_directory(&root, true).unwrap();
        Self(root)
    }
    fn config(&self, value: &Value) {
        let dir = self.0.join(".config/opencode");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("opencode.json"), value.to_string()).unwrap();
    }
    fn providers(&self) -> Vec<Provider> {
        providers_with(&self.0, &self.0.join(".local/share"), &|_| None)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn definition(base: &str, key: &str) -> Value {
    json!({
        "package":"@opencode/ai/providers/openai-compatible",
        "settings":{"baseURL":base, "apiKey":key},
        "models":{"example":{"modelID":"upstream/model"}}
    })
}
pub(crate) fn seed_test_cache(env: &RouteEnvironment, id: &str, at: f64, record: Value) {
    let ps = providers(&env.home);
    let provider = ps.iter().find(|p| p.id == id).unwrap();
    refresh_with(
        &env.state,
        provider.target().unwrap(),
        || Some(at),
        || Observed::Windows(record),
    )
    .unwrap();
}

fn response(used: f64) -> Value {
    json!({
        "api_version":1,
        "plan_used_pct":used,"period_end":"2026-12-31T12:00:00Z",
        "window_5h_used_pct":100,"resets_5h_at":"2026-12-09T14:00:00Z",
        "window_7d_used_pct":77.3,"resets_7d_at":"2026-12-12T12:00:00Z",
        "credits_remaining_micros":12345678,"model_window":{"used":2,"limit":1000}
    })
}
fn fill(state: &Path, p: &Provider, at: f64, used: f64) {
    refresh_with(
        state,
        p.target().unwrap(),
        || Some(at),
        || Observed::Windows(response(used)),
    )
    .unwrap();
}

#[test]
fn explicit_host_not_provider_name_identifies_openkodo() {
    let origin = "https://api.openkodo.ai/v1";
    assert!(trusted_base(origin));
    assert!(trusted_base("https://API.OpenKodo.AI:443/v1"));
    for input in [
        "http://api.openkodo.ai/v1",
        "https://api.openkodo.ai.evil.invalid/v1",
        "https://evil.invalid/openkodo.ai",
        "https://api.openkodo.ai@evil.invalid/v1",
        "https://user@api.openkodo.ai/v1",
        "https://api.openkodo.ai:444/v1",
        "https://openkodo.ai/v1",
        "https://api.openkodo.ai./v1",
    ] {
        assert!(!trusted_base(input));
    }
    let f = Fixture::new();
    f.config(&json!({"providers":{
        "openkodo":definition("https://other.invalid/v1", KEY),
        "custom-alias":definition(origin, KEY)
    }}));
    let providers = f.providers();
    assert_eq!(
        providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        ["custom-alias"]
    );
    assert_eq!(
        providers[0].target(),
        Some(Credential::new(KEY).unwrap().target.as_str())
    );
}

#[test]
fn effective_openkodo_config_merges_jsonc_and_resolves_the_selected_file() {
    let f = Fixture::new();
    f.config(&json!({"providers":{"alias":definition("https://api.openkodo.ai/v1", KEY)}}));
    let dir = f.0.join(".config/opencode");
    // OpenCode 2 ignores the old compatibility import filename, including its allow/deny lists.
    std::fs::write(
        dir.join("config.json"),
        r#"{"disabled_providers":["alias"]}"#,
    )
    .unwrap();
    std::fs::write(dir.join("synthetic-key"), format!("{OTHER}\n")).unwrap();
    let higher = dir.join("opencode.jsonc");
    std::fs::write(
        &higher,
        r#"{
        // override only the credential, keep the low-priority endpoint
        "providers": {"alias": {"settings": {"apiKey":"{file:synthetic-key}",},},},
    }"#,
    )
    .unwrap();
    assert_eq!(
        f.providers()[0].target(),
        Some(Credential::new(OTHER).unwrap().target.as_str())
    );
    std::fs::write(
        &higher,
        r#"{"providers":{"alias":{"settings":{"baseURL":"https://other.invalid/v1"}}}}"#,
    )
    .unwrap();
    assert!(f.providers().is_empty());
    std::fs::write(
        &higher,
        r#"{"providers":{"alias":{"settings":{"apiKey":"{env:NOT_IN_ACP_CHILD}"}}}}"#,
    )
    .unwrap();
    assert!(f.providers()[0].target().is_none());
    std::fs::write(&higher, r#"{"providers":{"alias":{"models":{"example":{"settings":{"baseURL":"https://other.invalid/v1"}}}}}}"#).unwrap();
    assert!(f.providers()[0].target().is_none());
    // An active lower-layer provider plugin is not cancelled by an empty array above it.
    f.config(
        &json!({"providers":{"alias":definition("https://api.openkodo.ai/v1", KEY)},
        "plugins":["synthetic-provider-transform"]}),
    );
    std::fs::write(&higher, r#"{"plugins":[]}"#).unwrap();
    assert!(f.providers().is_empty());
}

#[test]
fn openkodo_cache_is_key_scoped_and_disabled_or_removed_providers_are_absent() {
    let f = Fixture::new();
    let a = definition("https://api.openkodo.ai/v1", KEY);
    let b = definition("https://api.openkodo.ai/v1", OTHER);
    f.config(&json!({"providers":{"alpha":a,"beta":b}}));
    let ps = f.providers();
    fill(&f.0, &ps[0], AT, 25.0);
    assert_eq!(ps[0].windows(&f.0, AT)["monthly"]["used"], 25.0);
    assert_eq!(ps[1].windows(&f.0, AT), json!({}));
    fill(&f.0, &ps[1], AT, 92.0);
    assert_eq!(ps[1].windows(&f.0, AT)["monthly"]["used"], 92.0);
    assert!(!ps[0].usage_record(&f.0, AT).to_string().contains(KEY));
    f.config(&json!({"providers":{"alpha":a,"beta":b},"enabled_providers":["alpha","beta"],"disabled_providers":["alpha"]}));
    assert_eq!(
        f.providers()
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        ["beta"]
    );
    f.config(&json!({"providers":{"alpha":a},"enabled_providers":[]}));
    assert!(f.providers().is_empty());
    f.config(&json!({"providers":{"alpha":definition("https://api.openkodo.ai/v1","ok_live_fixture_rotated")}}));
    assert_eq!(f.providers()[0].windows(&f.0, AT), json!({}));
    f.config(&json!({"providers":{"alpha":definition("https://unrelated.invalid",KEY)}}));
    assert!(f.providers().is_empty());
}

#[test]
fn openkodo_malformed_or_stale_windows_are_unknown_and_429_delays_the_next_attempt() {
    let f = Fixture::new();
    let mut res = response(0.0);
    res["window_5h_used_pct"] = json!(101);
    res["resets_7d_at"] = json!("2026-02-31T12:00:00Z");
    let parsed = parse(&res, AT).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed["monthly"]["used"], 0.0);
    assert!(parse(&json!({"api_version":2}), AT).is_none());
    let p = Provider {
        id: "p".into(),
        credential: Credential::new(KEY),
        missing: "sign_in_needed",
    };
    let id = p.target().unwrap();
    fill(&f.0, &p, AT, 12.0);
    assert_eq!(p.windows(&f.0, AT + MAX_AGE), json!({}));
    assert!(!due(&f.0, id, AT + POLL - 1.0));
    refresh_with(&f.0, id, || Some(AT + POLL), || Observed::Backoff(185.0)).unwrap();
    assert!(!due(&f.0, id, AT + POLL + 184.0));
    assert!(due(&f.0, id, AT + POLL + 185.0));
    assert_eq!(
        retry_seconds(
            &header::HeaderValue::from_static("90"),
            SystemTime::UNIX_EPOCH
        ),
        Some(90.0)
    );
    assert_eq!(
        retry_seconds(
            &header::HeaderValue::from_static("Thu, 01 Jan 1970 00:01:30 GMT"),
            SystemTime::UNIX_EPOCH
        ),
        Some(90.0)
    );
    assert_eq!(
        retry_seconds(
            &header::HeaderValue::from_static("invalid"),
            SystemTime::UNIX_EPOCH
        ),
        None
    );
}

#[test]
fn openkodo_settings_wire_projects_only_enabled_rows_and_preserves_other_sources() {
    use crate::config_read_model::ConfigurationReader;
    let f = Fixture::new();
    let env = RouteEnvironment {
        home: f.0.clone(),
        config: f.0.join("config"),
        state: f.0.join("state"),
        routing_override: None,
    };
    let dir = env.config.join("cortex");
    private_directory(&env.config, true).unwrap();
    private_directory(&env.state, true).unwrap();
    private_directory(&dir, true).unwrap();
    let conn = |id: &str, engine: &str| {
        json!({"id":id,"name":engine,"engine":engine,
        "provider":engine,"auth_mode":"native_account","key_kind":null,"endpoint":null,"launch_command":null,
        "credential_ref":{"kind":"engine_native_dir","path":env.home.join(engine),"owned":false},
        "approved_fingerprint":"fixture","state":"configured","qualified":true,"created_at":"now","updated_at":"now"})
    };
    let registry = json!({"schema_version":1,"connections":{
        "cn_0000000000a1":conn("cn_0000000000a1","opencode"),
        "cn_0000000000a2":conn("cn_0000000000a2","claude-agent-acp")
    }});
    write_private(&dir.join("connections.json"), &registry).unwrap();
    let p = definition("https://api.openkodo.ai/v1", KEY);
    f.config(&json!({"providers":{"custom":p}}));
    let observation = json!({"surfaces":{
        "user_defaults":{"ok":true,"result":{}},"routing":{"ok":true,"result":{}},
        "routing_profiles":{"ok":true,"result":{}}
    },"workspace":{},"entries":[]});
    let settings = || {
        ConfigurationReader::new(env.clone())
            .unwrap()
            .settings_with_readers(&observation, AT)
            .unwrap()
            .view
    };
    let reader = ConfigurationReader::new(env.clone()).unwrap();
    assert_eq!(reader.openkodo_targets().unwrap().len(), 1);
    let usage = settings()["usage"].clone();
    assert_eq!(usage[0]["engine"], "claude");
    assert_eq!(
        usage[1],
        json!({
            "engine":"openkodo","providerId":"custom","connected":true,
            "window":"monthly","windows":[],"usedPercent":null,"resetAt":null,"observedAt":null
        })
    );
    seed_test_cache(&env, "custom", AT, response(45.0));
    let refreshed = settings();
    let row = &refreshed["usage"][1];
    assert_eq!(row["usedPercent"], 45.0);
    assert_eq!(row["resetAt"], "2026-12-31T12:00:00Z");
    assert_eq!(row["windows"].as_array().unwrap().len(), 3);
    assert!(!refreshed.to_string().contains(KEY));
    f.config(&json!({"providers":{"custom":p},"disabled_providers":["custom"]}));
    assert!(reader.openkodo_targets().unwrap().is_empty());
    assert_eq!(settings()["usage"], json!([usage[0]]));
}

#[tokio::test]
async fn openkodo_transport_sends_only_one_authenticated_get_and_never_redirects() {
    let first = TcpListener::bind("127.0.0.1:0").unwrap();
    let second = TcpListener::bind("127.0.0.1:0").unwrap();
    let first_url = format!("http://{}/api/plugin/usage", first.local_addr().unwrap());
    assert!(client(true).unwrap().get(&first_url).send().await.is_err());
    let redirect = format!("http://{}/private", second.local_addr().unwrap());
    let expected = Credential::new(KEY).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = first.accept().unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "GET /api/plugin/usage HTTP/1.1\r\n");
        let mut authenticated = false;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                authenticated |= name.eq_ignore_ascii_case("authorization")
                    && value.trim() == format!("Bearer {KEY}");
            }
        }
        assert!(authenticated);
        write!(stream, "HTTP/1.1 307 Temporary Redirect\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let outcome = fetch(&client(false).unwrap(), &first_url, &expected.bearer).await;
    assert!(matches!(outcome, Observed::Failed));
    server.join().unwrap();
    second.set_nonblocking(true).unwrap();
    assert_eq!(
        second.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn the_observed_plan_name_is_kept_for_the_concurrency_limit() {
    let f = Fixture::new();
    f.config(&json!({"providers":{"openkodo":definition("https://api.openkodo.ai/v1", KEY)}}));
    let env = RouteEnvironment {
        home: f.0.clone(),
        config: f.0.join("config"),
        state: f.0.join("state"),
        routing_override: None,
    };
    private_directory(&env.state, true).unwrap();
    assert_eq!(plan(&env, "openkodo"), None, "nothing observed yet");
    let providers = f.providers();
    let mut with_plan = response(10.0);
    with_plan["plan"] = json!("Go");
    refresh_with(
        &env.state,
        providers[0].target().unwrap(),
        || Some(AT),
        || Observed::Windows(with_plan),
    )
    .unwrap();
    assert_eq!(plan(&env, "openkodo").as_deref(), Some("Go"));
    assert_eq!(plan(&env, "other"), None);
    // Odd text is not kept.
    assert_eq!(
        plan_name(&json!({"api_version":1,"plan":"Go\nrm -rf"})),
        None
    );
    assert_eq!(plan_name(&json!({"api_version":2,"plan":"Go"})), None);
}

fn real_shape() -> Value {
    // The shape of a real owner config: no apiKey (the key comes from the store or environment).
    json!({"providers":{"openkodo":{
        "name":"OpenKodo Pro",
        "env":["OPENKODO_KEY","OPENKODO_ALT"],
        "package":"@opencode/ai/providers/openai-compatible",
        "settings":{"baseURL":"https://api.openkodo.ai/v1"},
        "models":{"m":{"name":"M"}}
    }}})
}
fn store(f: &Fixture, body: Value) {
    let dir = f.0.join(".local/share/opencode");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("auth.json"), body.to_string()).unwrap();
}
fn target_of(f: &Fixture, env: &[(&str, &str)]) -> Option<String> {
    let env: BTreeMap<String, String> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let ps = providers_with(&f.0, &f.0.join(".local/share"), &|n| env.get(n).cloned());
    assert_eq!(ps.len(), 1, "the provider stays listed");
    ps[0].target().map(str::to_owned)
}
fn target(key: &str) -> Option<String> {
    Some(Credential::new(key).unwrap().target)
}

#[test]
fn without_a_key_source_the_provider_is_listed_with_no_target() {
    let f = Fixture::new();
    f.config(&real_shape());
    assert_eq!(target_of(&f, &[]), None);
    // A key in a variable the config does not list is not read.
    assert_eq!(target_of(&f, &[("OTHER_KEY", KEY)]), None);
}

#[test]
fn the_key_comes_from_the_listed_environment_variables_in_order() {
    let f = Fixture::new();
    f.config(&real_shape());
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", KEY)]), target(KEY));
    assert_eq!(target_of(&f, &[("OPENKODO_ALT", OTHER)]), target(OTHER));
    assert_eq!(
        target_of(&f, &[("OPENKODO_KEY", KEY), ("OPENKODO_ALT", OTHER)]),
        target(KEY)
    );
    // An empty variable is skipped; a value that is not an OpenKodo key is not used.
    assert_eq!(
        target_of(&f, &[("OPENKODO_KEY", ""), ("OPENKODO_ALT", OTHER)]),
        target(OTHER)
    );
    assert_eq!(
        target_of(&f, &[("OPENKODO_KEY", "sk-other-provider")]),
        None
    );
}

#[test]
fn the_key_store_entry_of_the_provider_is_used_and_beats_the_environment() {
    let f = Fixture::new();
    f.config(&real_shape());
    store(
        &f,
        json!({"openkodo":{"type":"api","key":OTHER},"another":{"type":"api","key":KEY}}),
    );
    assert_eq!(target_of(&f, &[]), target(OTHER));
    // OpenCode lists stored credentials before environment connections.
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", KEY)]), target(OTHER));
    // Only `type: "api"` entries of this provider id count.
    store(
        &f,
        json!({"openkodo":{"type":"oauth","access":KEY,"refresh":"x","expires":1}}),
    );
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", KEY)]), target(KEY));
    store(&f, json!({"openkodo":"not-an-object"}));
    assert_eq!(target_of(&f, &[]), None);
    std::fs::write(f.0.join(".local/share/opencode/auth.json"), "{broken").unwrap();
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", KEY)]), target(KEY));
}

#[test]
fn a_plain_config_key_beats_the_store_and_the_environment() {
    let f = Fixture::new();
    f.config(&json!({"providers":{"openkodo":definition("https://api.openkodo.ai/v1", KEY)}}));
    store(&f, json!({"openkodo":{"type":"api","key":OTHER}}));
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", OTHER)]), target(KEY));
}

#[test]
fn only_the_verified_openkodo_https_host_gets_a_key_from_the_store_or_environment() {
    for base in [
        "http://api.openkodo.ai/v1",
        "https://api.openkodo.ai.evil.test/v1",
        "https://evil.test/v1",
        "https://user@api.openkodo.ai/v1",
        "https://api.openkodo.ai:8443/v1",
    ] {
        let f = Fixture::new();
        let mut config = real_shape();
        config["providers"]["openkodo"]["settings"]["baseURL"] = json!(base);
        f.config(&config);
        store(&f, json!({"openkodo":{"type":"api","key":KEY}}));
        let env: BTreeMap<String, String> = [("OPENKODO_KEY".to_owned(), KEY.to_owned())].into();
        let ps = providers_with(&f.0, &f.0.join(".local/share"), &|n| env.get(n).cloned());
        assert!(ps.is_empty(), "{base} is not a usage provider");
    }
    // The request itself always goes to the fixed endpoint.
    assert!(ENDPOINT.starts_with("https://api.openkodo.ai/"));
}

#[test]
fn a_plugin_directory_keeps_the_provider_listed_and_still_uses_the_verified_route() {
    let f = Fixture::new();
    f.config(&real_shape());
    let plugins = f.0.join(".config/opencode/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(plugins.join("limits.js"), "export default {}").unwrap();
    // The key goes only to the fixed endpoint, which no OpenCode plugin can rewrite.
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", KEY)]), target(KEY));
    assert_eq!(target_of(&f, &[]), None);
}

#[test]
fn a_resolved_key_never_reaches_the_usage_row_cache_or_target() {
    let f = Fixture::new();
    f.config(&real_shape());
    store(&f, json!({"openkodo":{"type":"api","key":KEY}}));
    let ps = providers_with(&f.0, &f.0.join(".local/share"), &|_| None);
    fill(&f.0, &ps[0], AT, 12.0);
    let row = ps[0].usage_record(&f.0, AT + 1.0).to_string();
    let windows = ps[0].windows(&f.0, AT + 1.0).to_string();
    let target = ps[0].target().unwrap().to_owned();
    let cache = std::fs::read_to_string(cache_path(&f.0, &target)).unwrap();
    let secret = KEY.strip_prefix("ok_live_").unwrap();
    for text in [&row, &windows, &cache, &target] {
        assert!(!text.contains(secret) && !text.contains(KEY));
    }
    assert!(row.contains("openkodo"));
    assert!(Credential::new(&format!("{KEY} \n")).is_none());
}

fn database(f: &Fixture, rows: &[(&str, Option<&str>, Option<i64>, i64, Value)]) {
    let dir = f.0.join(".local/share/opencode");
    std::fs::create_dir_all(&dir).unwrap();
    let conn = rusqlite::Connection::open(dir.join("opencode.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE `credential` (`id` text PRIMARY KEY, `integration_id` text, \
         `label` text NOT NULL, `value` text NOT NULL, `connector_id` text, `method_id` text, \
         `active` integer, `time_created` integer NOT NULL, `time_updated` integer NOT NULL);",
    )
    .unwrap();
    for (n, (integration, connector, active, created, value)) in rows.iter().enumerate() {
        conn.execute(
            "INSERT INTO credential (id, integration_id, label, value, connector_id, active, \
             time_created, time_updated) VALUES (?1, ?2, 'l', ?3, ?4, ?5, ?6, ?6)",
            rusqlite::params![
                format!("c{n}"),
                if integration.is_empty() {
                    None
                } else {
                    Some(*integration)
                },
                value.to_string(),
                connector,
                active,
                created
            ],
        )
        .unwrap();
    }
}
fn key_row(key: &str) -> Value {
    json!({"type":"key","key":key})
}

#[test]
fn the_key_comes_from_opencode_two_credential_database_before_the_environment() {
    let f = Fixture::new();
    f.config(&real_shape());
    database(
        &f,
        &[
            ("openkodo", None, Some(1), 10, key_row(KEY)),
            ("another", None, Some(1), 20, key_row(OTHER)),
        ],
    );
    assert_eq!(target_of(&f, &[]), target(KEY));
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", OTHER)]), target(KEY));
    // The database beats the legacy file.
    store(&f, json!({"openkodo":{"type":"api","key":OTHER}}));
    assert_eq!(target_of(&f, &[]), target(KEY));
}

#[test]
fn the_active_then_newest_api_key_credential_is_selected() {
    let f = Fixture::new();
    f.config(&real_shape());
    database(
        &f,
        &[
            ("openkodo", None, Some(0), 30, key_row(OTHER)),
            ("openkodo", None, Some(1), 10, key_row(KEY)),
            (
                "openkodo",
                None,
                None,
                40,
                json!({"type":"oauth","access":"x"}),
            ),
        ],
    );
    assert_eq!(target_of(&f, &[]), target(KEY));
    let g = Fixture::new();
    g.config(&real_shape());
    database(
        &g,
        &[
            ("openkodo", None, None, 10, key_row(KEY)),
            ("openkodo", None, None, 30, key_row(OTHER)),
            (
                "openkodo",
                None,
                None,
                50,
                json!({"type":"oauth","access":"x"}),
            ),
        ],
    );
    assert_eq!(target_of(&g, &[]), target(OTHER));
    // A legacy row stored by connector id only.
    let h = Fixture::new();
    h.config(&real_shape());
    database(&h, &[("", Some("openkodo"), Some(1), 10, key_row(KEY))]);
    assert_eq!(target_of(&h, &[]), target(KEY));
}

#[test]
fn an_unusable_database_falls_back_to_the_file_and_environment_without_error() {
    let f = Fixture::new();
    f.config(&real_shape());
    // No database, an unrelated provider only, then a corrupt file.
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", KEY)]), target(KEY));
    database(&f, &[("another", None, Some(1), 1, key_row(OTHER))]);
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", KEY)]), target(KEY));
    std::fs::write(f.0.join(".local/share/opencode/opencode.db"), "not sqlite").unwrap();
    assert_eq!(target_of(&f, &[("OPENKODO_KEY", KEY)]), target(KEY));
    // A key that is not an OpenKodo key is never sent.
    let g = Fixture::new();
    g.config(&real_shape());
    database(&g, &[("openkodo", None, Some(1), 1, key_row("sk-other"))]);
    assert_eq!(target_of(&g, &[]), None);
}

#[test]
fn the_database_is_opened_read_only_and_a_linked_database_is_ignored() {
    let f = Fixture::new();
    f.config(&real_shape());
    database(&f, &[("openkodo", None, Some(1), 1, key_row(KEY))]);
    let path = f.0.join(".local/share/opencode/opencode.db");
    let before = std::fs::read(&path).unwrap();
    assert_eq!(target_of(&f, &[]), target(KEY));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let link = f.0.join("linked");
    std::fs::create_dir_all(link.join("opencode")).unwrap();
    std::os::unix::fs::symlink(&path, link.join("opencode/opencode.db")).unwrap();
    assert_eq!(database_key(&link, "openkodo"), None);
}

#[test]
fn provider_options_shapes_are_accepted_with_strict_host_validation() {
    let package = "@opencode/ai/providers/openai-compatible";
    for (config, listed, keyed) in [
        // OpenCode 2 native `providers.<id>.options`.
        (
            json!({"providers":{"openkodo":{"package":package,
                "options":{"baseURL":"https://api.openkodo.ai/v1"}}}}),
            true,
            true,
        ),
        // Both tables name the same value.
        (
            json!({"providers":{"openkodo":{"package":package,
                "settings":{"baseURL":"https://api.openkodo.ai/v1"},
                "options":{"baseURL":"https://api.openkodo.ai/v1","timeout":1000}}}}),
            true,
            true,
        ),
        // Conflicting values are ambiguous; a foreign host is refused.
        (
            json!({"providers":{"openkodo":{"package":package,
                "settings":{"baseURL":"https://api.openkodo.ai/v1"},
                "options":{"baseURL":"https://evil.test/v1"}}}}),
            false,
            false,
        ),
        (
            json!({"providers":{"openkodo":{"package":package,
                "options":{"baseURL":"https://evil.test/v1"}}}}),
            false,
            false,
        ),
        // An unrecognised option is an override: listed, but the key is not used.
        (
            json!({"providers":{"openkodo":{"package":package,
                "options":{"baseURL":"https://api.openkodo.ai/v1","headers":{"x":"y"}}}}}),
            true,
            false,
        ),
        // Legacy table.
        (
            json!({"provider":{"openkodo":{"npm":"@ai-sdk/openai-compatible",
                "options":{"baseURL":"https://api.openkodo.ai/v1"}}}}),
            true,
            true,
        ),
    ] {
        let f = Fixture::new();
        f.config(&config);
        database(&f, &[("openkodo", None, Some(1), 1, key_row(KEY))]);
        let ps = f.providers();
        assert_eq!(!ps.is_empty(), listed, "{config}");
        if listed {
            assert_eq!(ps[0].target().is_some(), keyed, "{config}");
            if keyed {
                assert_eq!(ps[0].target(), target(KEY).as_deref());
            }
        }
    }
}

#[test]
fn a_database_key_never_reaches_the_usage_row_cache_or_target() {
    let f = Fixture::new();
    f.config(&real_shape());
    database(&f, &[("openkodo", None, Some(1), 1, key_row(KEY))]);
    let ps = f.providers();
    fill(&f.0, &ps[0], AT, 12.0);
    let secret = KEY.strip_prefix("ok_live_").unwrap();
    let target = ps[0].target().unwrap().to_owned();
    let cache = std::fs::read_to_string(cache_path(&f.0, &target)).unwrap();
    for text in [
        ps[0].usage_record(&f.0, AT + 1.0).to_string(),
        ps[0].windows(&f.0, AT + 1.0).to_string(),
        cache,
        target,
    ] {
        assert!(!text.contains(secret));
    }
}

fn real_model(variants: Value) -> Value {
    json!({"capabilities":{"tools":true},"family":"x","limit":{"context":1000,"output":100},"name":"M","variants":variants})
}

#[test]
fn native_variants_list_of_request_bodies_is_not_an_endpoint_override() {
    // OpenCode 2 stores reasoning variants as `[{"id":..,"body":{..}}]`.
    let list = json!([{"id":"low","body":{"reasoning_effort":"low"}},{"id":"high","body":{}}]);
    assert!(!has_model_override(&real_model(list)));
    assert!(!has_model_override(&real_model(json!([]))));
    for bad in [
        json!([{"id":"x","headers":{"a":"b"}}]),
        json!([{"id":"x","baseURL":"https://example.com"}]),
        json!([{"id":"x","body":"text"}]),
        json!(["x"]),
        json!("x"),
    ] {
        assert!(has_model_override(&real_model(bad.clone())), "{bad}");
    }
    // The legacy object form keeps its stricter rule.
    assert!(has_model_override(&real_model(json!({"v":{"options":{}}}))));
    assert!(!has_model_override(&real_model(json!({"v":{"name":"n"}}))));
}

#[test]
fn a_native_provider_with_list_variants_and_a_database_key_resolves_a_credential() {
    let f = Fixture::new();
    let mut def = definition("https://api.openkodo.ai/v1", KEY);
    def["settings"].as_object_mut().unwrap().remove("apiKey");
    def["models"] =
        json!({"m":real_model(json!([{"id":"low","body":{"reasoning_effort":"low"}}]))});
    f.config(&json!({"providers":{"openkodo":def}}));
    database(&f, &[("openkodo", None, Some(1), 1, key_row(KEY))]);
    let providers = f.providers();
    assert_eq!(providers.len(), 1);
    assert!(providers[0].target().is_some());
}

fn status_cache(f: &Fixture) -> (Provider, PathBuf) {
    f.config(&json!({"providers":{"openkodo":definition("https://api.openkodo.ai/v1", KEY)}}));
    let p = f.providers().remove(0);
    let state = f.0.join("state");
    private_directory(&state, true).unwrap();
    (p, state)
}

#[test]
fn a_missing_key_a_rejected_key_and_a_failed_fetch_are_specific_states() {
    let f = Fixture::new();
    // No key and an unsupported setup are told apart.
    let mut def = definition("https://api.openkodo.ai/v1", KEY);
    def["settings"].as_object_mut().unwrap().remove("apiKey");
    f.config(&json!({"providers":{"openkodo":def.clone()}}));
    let p = f.providers().remove(0);
    assert_eq!(p.status(&f.0, AT), Some("sign_in_needed"));
    assert_eq!(p.usage_record(&f.0, AT)["status"], "sign_in_needed");
    def["headers"] = json!({"x":"y"});
    f.config(&json!({"providers":{"openkodo":def}}));
    assert_eq!(
        f.providers().remove(0).status(&f.0, AT),
        Some("config_unsupported")
    );

    let (p, state) = status_cache(&f);
    assert_eq!(
        p.status(&state, AT),
        None,
        "before any attempt nothing is claimed"
    );
    let t = p.target().unwrap();
    refresh_with(&state, t, || Some(AT), || Observed::SignIn).unwrap();
    assert_eq!(p.status(&state, AT + 1.0), Some("sign_in_needed"));
    refresh_with(&state, t, || Some(AT + 100.0), || Observed::Failed).unwrap();
    assert_eq!(p.status(&state, AT + 101.0), Some("provider_error"));
    refresh_with(
        &state,
        t,
        || Some(AT + 200.0),
        || Observed::Windows(json!({"api_version":1})),
    )
    .unwrap();
    assert_eq!(p.status(&state, AT + 201.0), Some("provider_error"));
    // A usable response clears the state and reports windows.
    refresh_with(
        &state,
        t,
        || Some(AT + 300.0),
        || Observed::Windows(response(5.0)),
    )
    .unwrap();
    assert_eq!(p.status(&state, AT + 301.0), None);
    assert!(p.usage_record(&state, AT + 301.0)["windows"]
        .as_array()
        .is_some_and(|w| w.len() == 3));
    // A stopped refresh records nothing.
    refresh_with(&state, t, || Some(AT + 400.0), || Observed::Aborted);
    assert_eq!(p.status(&state, AT + 401.0), None);
}

#[tokio::test]
async fn an_unauthorized_answer_is_a_sign_in_state_not_a_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut line = String::new();
        let mut r = BufReader::new(s.try_clone().unwrap());
        while r.read_line(&mut line).unwrap() > 2 {
            line.clear();
        }
        s.write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n")
            .unwrap();
    });
    let client = client(false).unwrap();
    let bearer = header::HeaderValue::from_static("Bearer ok_live_fixture_one");
    let seen = fetch(
        &client,
        &format!("http://127.0.0.1:{port}/api/plugin/usage"),
        &bearer,
    )
    .await;
    assert!(matches!(seen, Observed::SignIn));
}

#[test]
fn usage_reads_the_credential_store_the_engine_launch_names_whatever_the_service_xdg_is() {
    let f = Fixture::new();
    f.config(&real_shape());
    database(&f, &[("openkodo", None, Some(1), 1, key_row(KEY))]);
    // One function names the owner's OpenCode data for the launch, the connection records and this reader.
    let dir = crate::machine::config_action::opencode_engine::native_data_dir(&f.0);
    assert_eq!(dir, f.0.join(".local/share/opencode"));
    assert!(dir.join("opencode.db").is_file());
    // The public entry never consults the service's own XDG_DATA_HOME (a Dev service's private root).
    let ps = providers(&f.0);
    assert_eq!(ps.len(), 1);
    assert!(ps[0].target().is_some(), "credential found: false");
}
