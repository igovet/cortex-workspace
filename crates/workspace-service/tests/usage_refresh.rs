#[path = "support/hermetic.rs"]
mod hermetic;
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use workspace_service::{
    config_read_model::{
        settings_view,
        usage_refresh::{
            checked_recently, merge, newest_codex, newest_codex_at, parse_claude,
            parse_claude_text, parse_codex, refresh, refresh_clocked, refresh_observed, Refresh,
            Windows, CREDITS_MAX_AGE_SECONDS, REFRESH_AFTER_SECONDS,
        },
        ConfigurationReader,
    },
    native_routes::RouteEnvironment,
};

/// 2026-11-16T12:00:00Z.
const NOW: f64 = 1_794_830_400.0;
/// 2026-11-17T02:59:00Z, as printed `Nov 17, 2:59am (UTC)`.
const RESET: f64 = 1_794_884_340.0;
const ID: &str = "cn_3aec66405544";

/// The shape installed Claude Code 2.1.323/2.1.325 prints for `-p /usage --output-format json`.
fn claude_output(result: &str) -> Value {
    json!({"type":"result","subtype":"success","is_error":false,"num_turns":0,"total_cost_usd":0,
        "local_command":"usage","duration_api_ms":0,"modelUsage":{},"stop_reason":null,
        "usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},
        "result":result})
}
const BOTH: &str = "You are currently using your subscription to power your Claude Code usage\n\n\
Current week (all models): 67% used · resets Nov 17, 2:59am (UTC)\n\
Current week (Fable): 2% used · resets Nov 17, 2:59am (UTC)\n\n\
What's contributing to your usage?\n  79%  Start fresh when you switch tasks · run /clear\n";
fn bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

#[test]
fn claude_usage_reads_both_weekly_windows_exactly() {
    let windows = parse_claude(&bytes(&claude_output(BOTH)), NOW).unwrap();
    assert_eq!(
        Value::Object(windows),
        json!({"seven_day":{"used":67.0,"resets_at":RESET},"seven_day_fable":{"used":2.0,"resets_at":RESET}})
    );
    // A session line is not a weekly window and its absence changes nothing.
    let with_session = format!("Current session: 12% used · resets 4pm (UTC)\n{BOTH}");
    assert_eq!(parse_claude_text(&with_session, NOW).unwrap().len(), 2);
}

#[test]
fn a_missing_fable_line_reports_only_the_general_window() {
    let text = "Current week (all models): 40% used · resets Nov 17, 2:59am (UTC)\n";
    let windows = parse_claude(&bytes(&claude_output(text)), NOW).unwrap();
    assert_eq!(windows.keys().collect::<Vec<_>>(), ["seven_day"]);
    assert_eq!(windows["seven_day"]["used"], 40.0);
}

#[test]
fn unparseable_lines_report_nothing_for_their_window() {
    for line in [
        "Current week (Fable): abc% used · resets Nov 17, 2:59am (UTC)",
        "Current week (Fable): 101% used · resets Nov 17, 2:59am (UTC)",
        "Current week (Fable): 2% used · resets whenever (UTC)",
        "Current week (Fable): 2% used · resets Nov 17, 2:59am (CET)",
        "Current week (Fable): 2% used · resets Nov 17, 13:59pm (UTC)",
        "Current week (Fable): 2% used · resets Feb 30, 2:59am (UTC)",
        // Further away than one weekly window: not a weekly reset.
        "Current week (Fable): 2% used · resets Dec 30, 2:59am (UTC)",
        // Already over.
        "Current week (Fable): 2% used · resets Nov 16, 2:59am (UTC)",
        "Current week (Fable): 2% used",
        "Current week (fable): 2% used · resets Nov 17, 2:59am (UTC)",
        "Current week (Fable) 2% used · resets Nov 17, 2:59am (UTC)",
        "Current week (Fable): 2 % used · resets Nov 17, 2:59am (UTC)",
    ] {
        let text =
            format!("Current week (all models): 67% used · resets Nov 17, 2:59am (UTC)\n{line}\n");
        let windows = parse_claude_text(&text, NOW).unwrap();
        assert_eq!(windows.keys().collect::<Vec<_>>(), ["seven_day"], "{line}");
    }
    // A reset in early January read late in December is next year's.
    let december = 1_798_632_000.0; // 2026-12-30T12:00:00Z
    let windows = parse_claude_text(
        "Current week (all models): 5% used · resets Jan 2, 6am (UTC)",
        december,
    )
    .unwrap();
    assert_eq!(windows["seven_day"]["resets_at"], 1_798_869_600.0); // 2027-01-02T06:00:00Z
                                                                    // Two lines for one window are ambiguous: nothing is trusted.
    let twice = format!("{BOTH}Current week (Fable): 9% used · resets Nov 17, 2:59am (UTC)\n");
    assert!(parse_claude_text(&twice, NOW).is_none());
}

#[test]
fn a_result_that_is_not_a_proven_free_local_command_is_never_trusted() {
    let good = claude_output(BOTH);
    assert!(parse_claude(&bytes(&good), NOW).is_some());
    let edits: [(&str, Value); 11] = [
        ("num_turns", json!(1)),
        ("total_cost_usd", json!(0.01)),
        ("is_error", json!(true)),
        ("subtype", json!("error_during_execution")),
        ("type", json!("assistant")),
        ("local_command", Value::Null),
        ("local_command", json!("cost")),
        ("duration_api_ms", json!(812)),
        ("modelUsage", json!({"claude-fable-5":{"inputTokens":3}})),
        (
            "usage",
            json!({"input_tokens":5,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}),
        ),
        ("result", json!(7)),
    ];
    for (key, value) in edits {
        let mut v = good.clone();
        v[key] = value;
        assert!(parse_claude(&bytes(&v), NOW).is_none(), "{key}");
    }
    let mut v = good.clone();
    v.as_object_mut().unwrap().remove("usage");
    assert!(parse_claude(&bytes(&v), NOW).is_none());
    for raw in [&b"not json"[..], b"[]", b"", b"{\"type\":\"result\"}"] {
        assert!(parse_claude(raw, NOW).is_none());
    }
    // An unknown, valid free result yields no windows rather than a guess.
    let other = parse_claude(
        &bytes(&claude_output(
            "/usage is only available for subscription plans.",
        )),
        NOW,
    );
    assert_eq!(other.unwrap().len(), 0);
}

/// The shape installed Codex 0.166.0 answers `account/rateLimits/read` with.
fn codex_response(primary: Value, secondary: Value) -> Value {
    json!({"id":2,"result":{"accountId":"redacted","ordinaryUsageAllowed":true,
        "rateLimits":{"limitId":"codex","primary":primary,"secondary":secondary,"planType":"pro"},
        "rateLimitsByLimitId":{}}})
}

#[test]
fn codex_account_read_keeps_the_rollout_window_names() {
    let weekly = json!({"usedPercent":33,"windowDurationMins":10080,"resetsAt":1794994458});
    let windows = parse_codex(&codex_response(weekly.clone(), Value::Null), NOW).unwrap();
    assert_eq!(
        Value::Object(windows),
        json!({"primary":{"used":33.0,"resets_at":1794994458.0,"window_minutes":10080}})
    );
    for bad in [
        json!({"usedPercent":"33","windowDurationMins":10080,"resetsAt":1794994458}),
        json!({"usedPercent":101,"windowDurationMins":10080,"resetsAt":1794994458}),
        json!({"usedPercent":33,"windowDurationMins":0,"resetsAt":1794994458}),
        json!({"usedPercent":33,"windowDurationMins":10080,"resetsAt":"soon"}),
        json!(7),
    ] {
        assert!(
            parse_codex(&codex_response(bad.clone(), Value::Null), NOW).is_none(),
            "{bad}"
        );
    }
    let mut other = codex_response(weekly.clone(), Value::Null);
    other["result"]["rateLimits"]["limitId"] = json!("codex_other");
    assert!(parse_codex(&other, NOW).is_none());
    let error = json!({"id":2,"error":{"code":-32600,"message":"not signed in"}});
    assert!(parse_codex(&error, NOW).is_none());
    // Another request's answer, or a foreign protocol version, is not this read.
    let mut wrong = codex_response(json!(null), Value::Null);
    wrong["id"] = json!(1);
    assert!(parse_codex(&wrong, NOW).is_none());
    let mut version = codex_response(json!(null), Value::Null);
    version["jsonrpc"] = json!("1.0");
    assert!(parse_codex(&version, NOW).is_none());
    version["jsonrpc"] = json!("2.0");
    assert!(parse_codex(&version, NOW).is_some());
    // An expired window is not reported.
    let over = json!({"usedPercent":90,"windowDurationMins":300,"resetsAt":NOW as i64});
    assert_eq!(
        parse_codex(&codex_response(weekly, over), NOW)
            .unwrap()
            .len(),
        1
    );
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "cw-usage-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for d in [
            root.clone(),
            root.join("state"),
            root.join("home"),
            root.join("config"),
        ] {
            fs::create_dir(&d).unwrap();
            fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(root)
    }
    fn state(&self) -> PathBuf {
        self.0.join("state")
    }
    fn cache(&self) -> Value {
        serde_json::from_slice(&fs::read(self.quota("json")).unwrap()).unwrap()
    }
    fn quota(&self, ext: &str) -> PathBuf {
        self.state().join(format!("cortex/quota/{ID}.{ext}"))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn parsed(v: Value) -> Windows {
    v.as_object().unwrap().clone()
}
fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn refresh_cadence_is_bounded_per_connection_and_failures_are_cached_too() {
    let f = Fixture::new();
    let mut runs = 0;
    let first = parsed(
        json!({"seven_day":{"used":54.0,"resets_at":RESET},"seven_day_fable":{"used":0.0,"resets_at":RESET}}),
    );
    let outcome = refresh(&f.state(), ID, NOW, || {
        runs += 1;
        Some(first.clone())
    });
    assert_eq!(outcome.unwrap(), Refresh::Checked { ok: true });
    assert_eq!(f.cache()["seven_day"]["used"], 54.0);
    assert_eq!(f.cache()["seven_day_fable"]["source"], "cli");
    assert_eq!(mode(&f.quota("json")), 0o600);
    assert_eq!(mode(&f.quota("cli-probe.json")), 0o600);
    assert_eq!(mode(&f.state().join("cortex/quota")), 0o700);
    // Within the interval nothing runs, however often it is asked.
    for later in [1.0, 60.0, REFRESH_AFTER_SECONDS - 1.0] {
        assert!(checked_recently(&f.state(), ID, NOW + later));
        let again = refresh(&f.state(), ID, NOW + later, || {
            runs += 1;
            None
        });
        assert_eq!(again.unwrap(), Refresh::Fresh);
    }
    assert_eq!(runs, 1);
    // After it, a newer value replaces the old one.
    let next = NOW + REFRESH_AFTER_SECONDS;
    let newer = parsed(
        json!({"seven_day":{"used":67.0,"resets_at":RESET},"seven_day_fable":{"used":2.0,"resets_at":RESET}}),
    );
    assert_eq!(
        refresh(&f.state(), ID, next, || Some(newer.clone())).unwrap(),
        Refresh::Checked { ok: true }
    );
    assert_eq!(f.cache()["seven_day"]["used"], 67.0);
    assert_eq!(f.cache()["seven_day_fable"]["observed_at"], next);
    // An untrusted read keeps the windows and is not retried before the interval.
    let failed = next + REFRESH_AFTER_SECONDS;
    assert_eq!(
        refresh(&f.state(), ID, failed, || None).unwrap(),
        Refresh::Checked { ok: false }
    );
    assert_eq!(f.cache()["seven_day"]["used"], 67.0);
    assert_eq!(
        refresh(&f.state(), ID, failed + 10.0, || panic!(
            "ran within the interval"
        ))
        .unwrap(),
        Refresh::Fresh
    );
}

#[test]
fn a_held_lock_or_unsafe_cache_is_never_raced_or_overwritten() {
    let f = Fixture::new();
    refresh(&f.state(), ID, NOW, || Some(Windows::new())).unwrap();
    let lock = cortex_core::store::locks::AccessLock::acquire(
        &f.quota("cli-probe.lock"),
        false,
        true,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let later = NOW + REFRESH_AFTER_SECONDS;
    assert_eq!(
        refresh(&f.state(), ID, later, || panic!("ran while locked")).unwrap(),
        Refresh::Busy
    );
    drop(lock);
    fs::write(f.quota("json"), b"{").unwrap();
    let outcome = refresh(&f.state(), ID, later, || Some(Windows::new()));
    assert_eq!(outcome.unwrap(), Refresh::Checked { ok: false });
    assert_eq!(fs::read(f.quota("json")).unwrap(), b"{");
    assert!(refresh(&f.state(), "../escape", later, || None).is_err());
}

#[test]
fn a_snapshot_drops_windows_it_no_longer_reports_but_never_other_sources() {
    let cache = json!({
        "seven_day":{"used":54.0,"resets_at":RESET,"observed_at":NOW - 600.0,"source":"cli"},
        "seven_day_fable":{"used":0.0,"resets_at":RESET,"observed_at":NOW - 600.0,"source":"cli"},
        "seven_day_opus":{"used":9.0,"resets_at":RESET,"observed_at":NOW - 600.0,"source":"event"},
        "seven_day_newer":{"used":1.0,"resets_at":RESET,"observed_at":NOW + 5.0,"source":"event"}
    });
    let read = parsed(
        json!({"seven_day":{"used":67.0,"resets_at":RESET},"seven_day_newer":{"used":50.0,"resets_at":RESET}}),
    );
    let merged = merge(&cache, &read, NOW);
    assert_eq!(merged["seven_day"]["used"], 67.0);
    assert!(merged.get("seven_day_fable").is_none());
    assert_eq!(merged["seven_day_opus"]["used"], 9.0);
    assert_eq!(merged["seven_day_newer"]["used"], 1.0);
}

#[test]
fn codex_display_takes_the_newer_of_rollout_and_account_read() {
    let rollout = json!({"primary":{"used":30.0,"resets_at":RESET,"window_minutes":10080,"observed_at":NOW - 3600.0}});
    let fresh = json!({"primary":{"used":33.0,"resets_at":RESET,"window_minutes":10080,"observed_at":NOW,"source":"cli"}});
    assert_eq!(newest_codex(&rollout, &fresh)["primary"]["used"], 33.0);
    let old = json!({"primary":{"used":20.0,"resets_at":RESET,"window_minutes":10080,"observed_at":NOW - 7200.0,"source":"cli"}});
    assert_eq!(newest_codex(&rollout, &old)["primary"]["used"], 30.0);
    // A cache value without a recorded read is never substituted.
    let unknown = json!({"primary":{"used":99.0}});
    assert_eq!(newest_codex(&rollout, &unknown)["primary"]["used"], 30.0);
}

/// Settings show each Claude weekly window by itself; unknown windows are absent, never zero.
#[test]
fn settings_carry_the_general_and_fable_windows_separately() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/settings-view-python.json")).unwrap();
    let mut input = fixture["cases"][0]["input"].clone();
    let claude =
        |windows: Value| json!([{"engine":"claude-agent-acp","id":"cn_a","windows":windows}]);
    input["usage_records"] = claude(json!([
        {"name":"seven_day_fable","usedPercent":2.0,"resetsAt":RESET,"observedAt":NOW},
        {"name":"seven_day","usedPercent":67.0,"resetsAt":RESET,"observedAt":NOW},
        {"name":"scoped_week","usedPercent":80.0,"resetsAt":RESET}
    ]));
    let view = settings_view(&input).unwrap();
    let row = &view["usage"][0];
    assert_eq!(row["engine"], "claude");
    assert_eq!(
        row["windows"],
        json!([
            {"name":"seven_day","usedPercent":67.0,"resetAt":"2026-11-17T02:59:00Z","observedAt":"2026-11-16T12:00:00Z"},
            {"name":"seven_day_fable","usedPercent":2.0,"resetAt":"2026-11-17T02:59:00Z","observedAt":"2026-11-16T12:00:00Z"}
        ])
    );
    input["usage_records"] = claude(json!([
        {"name":"seven_day","usedPercent":67.0,"resetsAt":RESET,"observedAt":NOW}
    ]));
    let view = settings_view(&input).unwrap();
    assert_eq!(view["usage"][0]["windows"].as_array().unwrap().len(), 1);
    input["usage_records"] = claude(json!([]));
    let view = settings_view(&input).unwrap();
    assert_eq!(view["usage"][0]["windows"], json!([]));
    assert!(view["usage"][0]["usedPercent"].is_null());
}

/// The reader turns a refreshed cache into dated windows; a later refresh replaces them.
#[test]
fn a_refreshed_cache_reaches_the_settings_read() {
    let f = Fixture::new();
    let home = f.0.join("home/.claude");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(f.0.join("config/cortex")).unwrap();
    fs::set_permissions(f.0.join("config/cortex"), fs::Permissions::from_mode(0o700)).unwrap();
    let registry = json!({"schema_version":1,"connections":{ID:{"id":ID,"name":"Claude","engine":"claude-agent-acp",
        "provider":"Fixture","auth_mode":"native_account","key_kind":null,"endpoint":null,"launch_command":null,
        "credential_ref":{"kind":"engine_native_dir","path":home,"owned":false},
        "approved_fingerprint":"untrusted","state":"configured","qualified":true,"created_at":"now","updated_at":"now"}}});
    let path = f.0.join("config/cortex/connections.json");
    fs::write(&path, serde_json::to_vec(&registry).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let reader = ConfigurationReader::new(RouteEnvironment {
        home: f.0.join("home"),
        config: f.0.join("config"),
        state: f.state(),
        routing_override: None,
    })
    .unwrap();
    assert_eq!(
        reader.usage_targets("claude-agent-acp").unwrap(),
        vec![(ID.to_owned(), home.clone())]
    );
    assert_eq!(reader.usage_targets("codex-acp").unwrap(), vec![]);
    let windows = |used: f64, at: f64| {
        refresh(&f.state(), ID, at, || Some(parsed(json!({"seven_day":{"used":used,"resets_at":RESET},"seven_day_fable":{"used":2.0,"resets_at":RESET}}))))
            .unwrap();
        reader.usage_cache(ID, "claude-agent-acp", at).unwrap()
    };
    let first = windows(54.0, NOW);
    let general = first
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "seven_day")
        .unwrap();
    assert_eq!(
        (
            general["usedPercent"].clone(),
            general["observedAt"].clone()
        ),
        (json!(54.0), json!(NOW))
    );
    let later = NOW + REFRESH_AFTER_SECONDS;
    let second = windows(67.0, later);
    let general = second
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "seven_day")
        .unwrap();
    assert_eq!(
        (
            general["usedPercent"].clone(),
            general["observedAt"].clone()
        ),
        (json!(67.0), json!(later))
    );
}

fn bucket_read(credits: Option<Value>) -> Windows {
    let weekly = json!({"usedPercent":33,"windowDurationMins":10080,"resetsAt":1794994458});
    let mut response = codex_response(weekly, Value::Null);
    if let Some(credits) = credits {
        response["result"]["rateLimits"]["credits"] = credits;
    }
    parse_codex(&response, NOW).unwrap()
}

/// The credits object of the same bucket is an observation: omitted is nothing,
/// explicit null or malformed is an explicit unknown, anything else is the state as
/// reported (rollout names, so the routing policy reads one shape).
#[test]
fn codex_account_read_keeps_the_credit_observation_of_its_bucket() {
    assert!(bucket_read(None).get("credits").is_none());
    assert_eq!(
        bucket_read(Some(
            json!({"hasCredits":true,"unlimited":true,"balance":null})
        ))["credits"],
        json!({"has_credits":true,"unlimited":true})
    );
    assert_eq!(
        bucket_read(Some(
            json!({"hasCredits":true,"unlimited":false,"balance":"12.5"})
        ))["credits"],
        json!({"has_credits":true,"unlimited":false,"balance":"12.5"})
    );
    assert_eq!(
        bucket_read(Some(
            json!({"hasCredits":false,"unlimited":false,"balance":"0"})
        ))["credits"],
        json!({"has_credits":false,"unlimited":false,"balance":"0"})
    );
    for unknown in [
        Value::Null,
        json!({}),
        json!({"hasCredits":"yes","unlimited":true}),
        json!({"hasCredits":true}),
        json!(5),
    ] {
        let windows = bucket_read(Some(unknown.clone()));
        assert_eq!(windows["credits"], json!({"unknown":true}), "{unknown}");
        assert_eq!(windows["primary"]["used"], 33.0, "the window is untouched");
    }
}

/// The cache keeps each read's credit observation with its read time; an omitted
/// key leaves the older state, an explicit unknown replaces it, and a newer
/// observation of another source is never overwritten.
#[test]
fn account_read_credits_are_cached_per_read_and_an_omitted_key_keeps_the_older_state() {
    let unlimited = json!({"hasCredits":true,"unlimited":true,"balance":null});
    let first = merge(&json!({}), &bucket_read(Some(unlimited)), NOW);
    assert_eq!(first["credits"]["unlimited"], true);
    assert_eq!(first["credits"]["observed_at"], NOW);
    assert_eq!(first["credits"]["source"], "cli");
    let second = merge(&first, &bucket_read(None), NOW + 300.0);
    assert_eq!(
        second["credits"], first["credits"],
        "an omitted key erases nothing"
    );
    assert_eq!(second["primary"]["observed_at"], NOW + 300.0);
    let third = merge(&second, &bucket_read(Some(Value::Null)), NOW + 600.0);
    assert_eq!(third["credits"]["unknown"], true);
    assert_eq!(third["credits"]["observed_at"], NOW + 600.0);
    assert!(third["credits"].get("unlimited").is_none());
    // The cache never records the parser's note of an unreadable window.
    assert!(third.get("unreadable").is_none());
}

/// One unreadable window is dropped on its own; its readable sibling stays and the
/// older cached value of the unreadable window is kept (fail closed). A response
/// with no readable window at all is refused.
#[test]
fn an_unreadable_account_window_is_dropped_alone_and_keeps_its_older_cached_value() {
    let good = json!({"usedPercent":33,"windowDurationMins":10080,"resetsAt":1794994458});
    let bad = json!({"usedPercent":101,"windowDurationMins":10080,"resetsAt":1794994458});
    for (primary, secondary, kept, dropped) in [
        (good.clone(), bad.clone(), "primary", "secondary"),
        (bad.clone(), good.clone(), "secondary", "primary"),
    ] {
        let windows = parse_codex(&codex_response(primary, secondary), NOW)
            .expect("the readable sibling survives");
        assert!(windows.contains_key(kept), "{kept}");
        assert!(!windows.contains_key(dropped), "{dropped}");
        let mut cache = serde_json::Map::new();
        cache.insert(
            dropped.to_owned(),
            json!({"used":100.0,"resets_at":RESET,"observed_at":NOW - 300.0,"source":"cli"}),
        );
        let merged = merge(&Value::Object(cache), &windows, NOW);
        assert_eq!(
            merged[dropped]["used"], 100.0,
            "{dropped} keeps its older value"
        );
        assert_eq!(merged[kept]["used"], 33.0, "{kept}");
        assert!(merged.get("unreadable").is_none());
    }
    // A window the response no longer carries is removed, as before.
    let cache = json!({"secondary":{"used":100.0,"resets_at":RESET,"observed_at":NOW - 300.0,"source":"cli"}});
    let only_primary = parse_codex(&codex_response(good.clone(), Value::Null), NOW).unwrap();
    assert!(merge(&cache, &only_primary, NOW).get("secondary").is_none());
    // No readable window: refused, whatever the sibling is.
    assert!(parse_codex(&codex_response(bad.clone(), bad.clone()), NOW).is_none());
    assert!(parse_codex(&codex_response(bad.clone(), Value::Null), NOW).is_none());
    assert!(parse_codex(&codex_response(Value::Null, bad), NOW).is_none());
}

/// A response removes cached windows only when it carries a recognizable
/// rate-limit snapshot. An empty or unrecognized bucket is no observation (refused,
/// the cache untouched); a credit-only bucket updates credits and nothing else; an
/// explicit null window pair is a snapshot that says no window exists.
#[test]
fn only_a_recognized_snapshot_can_remove_a_cached_window() {
    let response = |limits: Value| json!({"id":2,"result":{"rateLimits":limits}});
    let cache = json!({
        "primary":{"used":100.0,"resets_at":LIVE_RESET,"observed_at":NOW - 300.0,"source":"cli"},
        "credits":{"has_credits":false,"unlimited":false,"observed_at":NOW - 300.0,"source":"cli"}
    });
    for unrecognized in [
        json!({}),
        json!({"unexpected":1}),
        json!({"limitId":"codex"}),
        json!({"limitId":"codex","windows":[]}),
    ] {
        assert!(
            parse_codex(&response(unrecognized.clone()), NOW).is_none(),
            "{unrecognized}"
        );
    }
    // Credit-only: credits replaced, windows untouched.
    let credit_only = parse_codex(
        &response(json!({"limitId":"codex","credits":{"hasCredits":true,"unlimited":true}})),
        NOW,
    )
    .unwrap();
    let merged = merge(&cache, &credit_only, NOW);
    assert_eq!(merged["credits"]["unlimited"], true);
    assert_eq!(
        merged["primary"]["used"], 100.0,
        "a credit-only read removes no window"
    );
    assert!(merged.get("credits_only").is_none());
    // Explicit null windows are a recognized snapshot: the cached windows go.
    let none = parse_codex(
        &response(json!({"limitId":"codex","primary":null,"secondary":null})),
        NOW,
    )
    .unwrap();
    assert!(merge(&cache, &none, NOW).get("primary").is_none());
    // A recognized snapshot that omits a window removes only that window.
    let secondary_only = parse_codex(
        &response(json!({"limitId":"codex","secondary":{"usedPercent":5,"windowDurationMins":10080,"resetsAt":1794994458}})),
        NOW,
    )
    .unwrap();
    let merged = merge(&cache, &secondary_only, NOW);
    assert!(merged.get("primary").is_none());
    assert_eq!(merged["secondary"]["used"], 5.0);
}

const LIVE_RESET: f64 = 4_102_444_800.0;

/// The flat display of a Codex observation follows the newest USABLE scope, the
/// authenticated-read cache included, and never mixes the fields of two scopes.
#[test]
fn codex_display_follows_the_newest_usable_scope_and_never_mixes_scopes() {
    let unlimited = json!({"has_credits":true,"unlimited":true,"observed_at":NOW - 3600.0});
    let rollout = json!({
        "scope":"spark",
        "primary":{"used":5.0,"resets_at":1.0,"observed_at":NOW - 60.0},
        "scopes":[
            {"scope":"codex","secondary":{"used":70.0,"resets_at":LIVE_RESET,"observed_at":NOW - 3600.0},"credits":unlimited},
            {"scope":"spark","primary":{"used":5.0,"resets_at":1.0,"observed_at":NOW - 60.0}}
        ]
    });
    let live_cli = json!({"primary":{"used":33.0,"resets_at":LIVE_RESET,"window_minutes":10080,"observed_at":NOW,"source":"cli"}});
    // A live cached window beats an expired window of another scope, with the
    // rollout fields of its own scope only.
    let flat = newest_codex(&rollout, &live_cli);
    assert_eq!(flat["scope"], "codex");
    assert_eq!(flat["primary"]["used"], 33.0);
    assert_eq!(flat["secondary"]["used"], 70.0);
    assert_eq!(flat["credits"]["unlimited"], true);
    // With no cache the only usable scope is shown, not the newer expired one.
    let flat = newest_codex(&rollout, &json!({}));
    assert_eq!(flat["scope"], "codex");
    assert!(flat.get("primary").is_none());
    assert_eq!(flat["secondary"]["used"], 70.0);
    // A newer usable scope wins whole: nothing of the older scope leaks into it.
    let newer = json!({
        "scope":"spark",
        "primary":{"used":5.0,"resets_at":LIVE_RESET,"observed_at":NOW - 60.0},
        "scopes":[
            {"scope":"codex","secondary":{"used":70.0,"resets_at":LIVE_RESET,"observed_at":NOW - 3600.0},"credits":unlimited},
            {"scope":"spark","primary":{"used":5.0,"resets_at":LIVE_RESET,"observed_at":NOW - 60.0}}
        ]
    });
    let flat = newest_codex(&newer, &json!({}));
    assert_eq!(flat["scope"], "spark");
    assert_eq!(flat["primary"]["used"], 5.0);
    assert!(flat.get("secondary").is_none());
    assert!(flat.get("credits").is_none());
    // The cache window is the newest: it takes its scope, never the spark fields.
    let flat = newest_codex(&newer, &live_cli);
    assert_eq!(flat["scope"], "codex");
    assert_eq!(flat["primary"]["used"], 33.0);
    assert_eq!(flat["secondary"]["used"], 70.0);
    // The routing list keeps every scope, the cache joined to the default one only.
    let scopes = flat["scopes"].as_array().unwrap();
    let codex = scopes.iter().find(|s| s["scope"] == "codex").unwrap();
    let spark = scopes.iter().find(|s| s["scope"] == "spark").unwrap();
    assert_eq!(codex["primary"]["used"], 33.0);
    assert_eq!(spark["primary"]["used"], 5.0);
}

/// Authenticated-read credits join the default scope only and are authoritative
/// for it: a rollout never overrides them, whatever its time, and they expire to
/// unknown (never to the rollout) once older than the freshness bound.
#[test]
fn codex_display_merges_account_read_credits_with_rollout_credits_per_scope() {
    let rollout_credits = |at: f64, unlimited: bool| json!({"has_credits":unlimited,"unlimited":unlimited,"observed_at":at});
    let rollout = json!({
        "scope":"codex",
        "primary":{"used":10.0,"resets_at":LIVE_RESET,"observed_at":NOW - 100.0},
        "credits":rollout_credits(NOW - 100.0, true),
        "scopes":[
            {"scope":"codex","primary":{"used":10.0,"resets_at":LIVE_RESET,"observed_at":NOW - 100.0},"credits":rollout_credits(NOW - 100.0, true)},
            {"scope":"spark","credits":rollout_credits(NOW - 100.0, true)}
        ]
    });
    let cache = |credits: Value| json!({"credits":credits});
    let none = json!({"has_credits":false,"unlimited":false,"observed_at":NOW,"source":"cli"});
    let newest_codex = |rollout: &Value, cache: &Value| newest_codex_at(rollout, cache, NOW + 10.0);
    let flat = newest_codex(&rollout, &cache(none.clone()));
    assert_eq!(
        flat["credits"]["unlimited"], false,
        "a newer read withdraws"
    );
    let scopes = flat["scopes"].as_array().unwrap();
    let by = |id: &str| scopes.iter().find(|s| s["scope"] == id).unwrap().clone();
    assert_eq!(by("codex")["credits"]["unlimited"], false);
    assert_eq!(
        by("spark")["credits"]["unlimited"],
        true,
        "another scope is untouched"
    );
    let old =
        json!({"has_credits":false,"unlimited":false,"observed_at":NOW - 200.0,"source":"cli"});
    let flat = newest_codex(&rollout, &cache(old));
    assert_eq!(
        flat["credits"]["unlimited"], false,
        "an authenticated read stands against a rollout line of any time"
    );
    // Credit state older than the freshness bound is unknown, not the rollout's.
    let stale = json!({"has_credits":false,"unlimited":false,"observed_at":NOW,"source":"cli"});
    let flat = newest_codex_at(&rollout, &cache(stale), NOW + CREDITS_MAX_AGE_SECONDS + 1.0);
    assert_eq!(
        flat["credits"]["unknown"], true,
        "expired credits are unknown"
    );
    assert!(flat["credits"].get("unlimited").is_none());
    assert_eq!(
        newest_codex_at(
            &rollout,
            &cache(none.clone()),
            NOW + CREDITS_MAX_AGE_SECONDS
        )["credits"]["unlimited"],
        false,
        "the bound itself is still fresh"
    );
    let unknown = json!({"unknown":true,"observed_at":NOW,"source":"cli"});
    let flat = newest_codex(&rollout, &cache(unknown));
    assert_eq!(flat["credits"]["unknown"], true);
    // A credit record without a recorded read is never substituted.
    let flat = newest_codex(
        &rollout,
        &cache(json!({"has_credits":false,"unlimited":false})),
    );
    assert_eq!(flat["credits"]["unlimited"], true);
    // No authenticated credit state at all: the rollout stands.
    assert_eq!(
        newest_codex(&rollout, &json!({}))["credits"]["unlimited"],
        true
    );
    // A rollout that lists no scopes is one undivided observation.
    let flat = newest_codex(
        &json!({"primary":{"used":10.0,"resets_at":LIVE_RESET}}),
        &cache(none),
    );
    assert_eq!(flat["credits"]["unlimited"], false);
}

/// Review finding 4, through the real Settings read: an expired window of another
/// scope must not hide a live window of the authenticated-read cache.
#[test]
fn settings_show_a_live_cached_account_window_beside_an_expired_other_scope_window() {
    let corpus: Value =
        serde_json::from_str(include_str!("fixtures/config-readers-python.json")).unwrap();
    let case = &corpus["cases"][0];
    let f = Fixture::new();
    let root = f.0.to_str().unwrap();
    let private = |path: &Path| {
        fs::create_dir_all(path).unwrap();
        for directory in path.ancestors().take_while(|d| d.starts_with(&f.0)) {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
    };
    let write = |path: PathBuf, bytes: Vec<u8>| {
        private(path.parent().unwrap());
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let raw = case["raw"].as_str().unwrap().replace("@ROOT@", root);
    write(f.0.join("config/cortex/connections.json"), raw.into_bytes());
    private(&f.0.join("home/.codex"));
    write(
        f.0.join("state/cortex/quota/cn_000000000002.json"),
        case["cache"].to_string().into_bytes(),
    );
    write(
        f.0.join("state/cortex/context_windows/cn_000000000001.json"),
        case["contexts"].to_string().into_bytes(),
    );
    let input: Value =
        serde_json::from_str(&case["input"].to_string().replace("@ROOT@", root)).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let spark = json!({"timestamp":"2026-11-13T10:00:00Z","payload":{"rate_limits":{
        "limit_id":"spark","primary":{"used_percent":5.0,"resets_at":now - 3600.0,"window_minutes":300}}}});
    write(
        f.0.join("home/.codex/sessions/2026/11/13/rollout.jsonl"),
        spark.to_string().into_bytes(),
    );
    let cache = json!({"primary":{"used":33.0,"resets_at":now + 86_400.0,"window_minutes":10080,
        "observed_at":now,"source":"cli"}});
    write(
        f.0.join("state/cortex/quota/cn_000000000001.json"),
        cache.to_string().into_bytes(),
    );
    let reader = ConfigurationReader::new(RouteEnvironment {
        home: f.0.join("home"),
        config: f.0.join("config"),
        state: f.state(),
        routing_override: None,
    })
    .unwrap();
    let read = reader.settings_with_readers(&input, now).unwrap();
    assert!(read.diagnostics.is_empty(), "{:?}", read.diagnostics);
    let codex = read.view["usage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["engine"] == "codex")
        .unwrap();
    assert_eq!(
        codex["usedPercent"], 33.0,
        "the live cached window is shown: {codex}"
    );
    // Control: with nothing live anywhere the pane shows no window rather than the expired one.
    write(
        f.0.join("state/cortex/quota/cn_000000000001.json"),
        b"{}".to_vec(),
    );
    let read = reader.settings_with_readers(&input, now).unwrap();
    let codex = read.view["usage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["engine"] == "codex")
        .unwrap();
    assert!(codex["usedPercent"].is_null(), "{codex}");
}

fn weekly_window(used: u64) -> Value {
    json!({"usedPercent":used,"windowDurationMins":10080,"resetsAt":LIVE_RESET as i64})
}
fn session_window(used: u64) -> Value {
    json!({"usedPercent":used,"windowDurationMins":300,"resetsAt":LIVE_RESET as i64})
}
fn bucket_response(limits: Value) -> Value {
    let mut bucket = json!({"limitId":"codex"});
    for (key, value) in limits.as_object().unwrap() {
        bucket[key.as_str()] = value.clone();
    }
    json!({"id":2,"result":{"rateLimits":bucket}})
}

/// The credit field of a recognized authenticated scope is an observation of its
/// own: it does not depend on whether any sibling window decodes. Explicit none,
/// null, malformed and finite-balance credits revoke coverage and an explicit
/// unlimited state is a sufficient control, while the cached windows an unreadable
/// window set says nothing about stay exactly as they were (neither removed nor
/// renewed). An omitted `credits` key observes nothing at all.
#[test]
fn an_unreadable_window_set_never_hides_the_credit_observation_of_its_bucket() {
    let cache = json!({
        "primary":{"used":100.0,"resets_at":LIVE_RESET,"window_minutes":10080,"observed_at":NOW - 300.0,"source":"cli"},
        "secondary":{"used":60.0,"resets_at":LIVE_RESET,"window_minutes":10080,"observed_at":NOW - 300.0,"source":"cli"},
        "credits":{"has_credits":true,"unlimited":true,"observed_at":NOW - 300.0,"source":"cli"}
    });
    let bad = || weekly_window(101);
    let unreadable_shapes = [
        json!({"primary":bad()}),
        json!({"primary":bad(),"secondary":Value::Null}),
        json!({"primary":Value::Null,"secondary":bad()}),
        json!({"primary":bad(),"secondary":bad()}),
        json!({"primary":"7","secondary":json!(-5)}),
    ];
    let cases = [
        (
            "explicit none",
            json!({"hasCredits":false,"unlimited":false,"balance":"0"}),
            json!({"has_credits":false,"unlimited":false,"balance":"0"}),
        ),
        ("explicit null", Value::Null, json!({"unknown":true})),
        (
            "malformed",
            json!({"hasCredits":"yes"}),
            json!({"unknown":true}),
        ),
        (
            "finite balance",
            json!({"hasCredits":true,"unlimited":false,"balance":"5000"}),
            json!({"has_credits":true,"unlimited":false,"balance":"5000"}),
        ),
        (
            "sufficient",
            json!({"hasCredits":true,"unlimited":true,"balance":null}),
            json!({"has_credits":true,"unlimited":true}),
        ),
    ];
    for (name, credits, expected) in cases {
        for shape in &unreadable_shapes {
            let mut limits = shape.clone();
            limits["credits"] = credits.clone();
            let case = format!("{name}, {shape}");
            let parsed = parse_codex(&bucket_response(limits), NOW)
                .unwrap_or_else(|| panic!("the credit observation is not lost: {case}"));
            let merged = merge(&cache, &parsed, NOW);
            let mut want = expected.clone();
            want["observed_at"] = json!(NOW);
            want["source"] = json!("cli");
            assert_eq!(merged["credits"], want, "{case}");
            // The windows of an unreadable set stay as they were: not removed, not renewed.
            for window in ["primary", "secondary"] {
                assert_eq!(merged[window], cache[window], "{window} untouched: {case}");
            }
            assert!(merged.get("unreadable").is_none() && merged.get("credits_only").is_none());
        }
    }
    // Omission observes nothing: no readable window and no credits is refused, so the
    // cache neither renews nor revokes anything.
    for shape in &unreadable_shapes {
        assert!(
            parse_codex(&bucket_response(shape.clone()), NOW).is_none(),
            "{shape}"
        );
    }
    // A readable sibling is unchanged: its window is read and the credit field applies.
    let mixed = parse_codex(
        &bucket_response(
            json!({"primary":bad(),"secondary":weekly_window(7),"credits":Value::Null}),
        ),
        NOW,
    )
    .unwrap();
    let merged = merge(&cache, &mixed, NOW);
    assert_eq!(merged["secondary"]["used"], 7.0);
    assert_eq!(merged["primary"], cache["primary"]);
    assert_eq!(merged["credits"]["unknown"], true);
}

/// The cost journal's weekly samples, in file order, as `(time, window, used)`.
fn journal_samples(f: &Fixture) -> Vec<(f64, String, f64)> {
    fs::read_to_string(f.state().join("cortex/routing-cost.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["k"] == "s")
        .map(|v| {
            assert_eq!(v["c"], ID);
            (
                v["t"].as_f64().unwrap(),
                v["w"].as_str().unwrap().to_owned(),
                v["u"].as_f64().unwrap(),
            )
        })
        .collect()
}

/// Review finding 3. The observed-cost journal receives only the weekly windows the
/// current authenticated response newly supplied, at that response's own time. A
/// window the cache merely kept (a credit-only read, an unreadable sibling, an
/// unreadable window set, a refused, omitted or failed read) is never appended as a
/// fresh sample, so it can never split a mixed interval.
#[test]
fn only_a_newly_accepted_live_weekly_window_is_journaled_at_its_own_time() {
    let f = Fixture::new();
    let state = f.state();
    let at = |n: f64| NOW + n * REFRESH_AFTER_SECONDS;
    let poll = |when: f64, limits: Option<Value>| {
        refresh(&state, ID, when, || {
            limits.and_then(|l| parse_codex(&bucket_response(l), when))
        })
        .unwrap()
    };
    let unlimited = json!({"hasCredits":true,"unlimited":true,"balance":null});
    assert_eq!(
        poll(
            at(0.0),
            Some(
                json!({"primary":session_window(5),"secondary":weekly_window(40),"credits":unlimited})
            )
        ),
        Refresh::Checked { ok: true }
    );
    assert_eq!(
        journal_samples(&f),
        [(at(0.0), "secondary".to_owned(), 40.0)]
    );
    // Nothing below may add a sample or renew the retained weekly window.
    let retained = [
        ("credit-only", Some(json!({"credits":unlimited})), true),
        (
            "unreadable weekly sibling",
            Some(
                json!({"primary":session_window(6),"secondary":weekly_window(101),"credits":unlimited}),
            ),
            true,
        ),
        (
            "unreadable window set with credits",
            Some(
                json!({"primary":weekly_window(101),"secondary":weekly_window(102),"credits":Value::Null}),
            ),
            true,
        ),
        (
            "unreadable window set without credits",
            Some(json!({"primary":weekly_window(101),"secondary":weekly_window(102)})),
            false,
        ),
        ("unrecognized bucket", Some(json!({"unexpected":1})), false),
        ("failed read", None, false),
    ];
    for (i, (name, limits, trusted)) in retained.into_iter().enumerate() {
        let when = at(1.0 + i as f64);
        assert_eq!(
            poll(when, limits),
            Refresh::Checked { ok: trusted },
            "{name}"
        );
        assert_eq!(
            journal_samples(&f).len(),
            1,
            "{name}: no sample from retained data"
        );
        assert_eq!(
            f.cache()["secondary"]["observed_at"],
            at(0.0),
            "{name}: not renewed"
        );
        assert_eq!(f.cache()["secondary"]["used"], 40.0, "{name}");
    }
    // A real read again: one sample, at this read's own time and value.
    let last = at(10.0);
    assert_eq!(
        poll(
            last,
            Some(json!({"primary":session_window(7),"secondary":weekly_window(45)}))
        ),
        Refresh::Checked { ok: true }
    );
    assert_eq!(
        journal_samples(&f),
        [
            (at(0.0), "secondary".to_owned(), 40.0),
            (last, "secondary".to_owned(), 45.0)
        ]
    );
}

/// A window the merge declines (the cache holds a newer observation of it) is not
/// newly accepted, so it is not journaled either; its accepted siblings are.
#[test]
fn a_window_the_cache_declines_is_not_journaled() {
    let f = Fixture::new();
    let state = f.state();
    refresh(&state, ID, NOW - 1000.0, || Some(Windows::new())).unwrap();
    let cache = json!({"seven_day":{"used":9.0,"resets_at":RESET,"observed_at":NOW + 5.0,"source":"event"}});
    fs::write(f.quota("json"), cache.to_string()).unwrap();
    fs::set_permissions(f.quota("json"), fs::Permissions::from_mode(0o600)).unwrap();
    let read = parsed(
        json!({"seven_day":{"used":50.0,"resets_at":RESET},"seven_day_fable":{"used":3.0,"resets_at":RESET}}),
    );
    assert_eq!(
        refresh(&state, ID, NOW, || Some(read.clone())).unwrap(),
        Refresh::Checked { ok: true }
    );
    assert_eq!(
        f.cache()["seven_day"]["used"],
        9.0,
        "the newer observation stands"
    );
    assert_eq!(
        journal_samples(&f),
        [(NOW, "seven_day_fable".to_owned(), 3.0)]
    );
}

/// The span of every journaled weekly sample, `(sent, received, used)`.
fn journal_spans(f: &Fixture) -> Vec<(f64, f64, f64)> {
    fs::read_to_string(f.state().join("cortex/routing-cost.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["k"] == "s")
        .map(|v| {
            (
                v["s"].as_f64().unwrap(),
                v["t"].as_f64().unwrap(),
                v["u"].as_f64().unwrap(),
            )
        })
        .collect()
}

/// Review finding 2. Two clocks: the read is scheduled at `started` (the probe record,
/// so the cadence and the backoff after a failure), but a window the response supplied
/// is stamped with the time the response was received, and the cost journal keeps the
/// whole request span. A failed read has no response, so it takes no receipt time and
/// journals nothing; a receipt that precedes the request (a clock step) is the request.
#[test]
fn a_delayed_response_is_stamped_at_its_receipt_and_journals_its_span() {
    let f = Fixture::new();
    let state = f.state();
    let weekly = |used: u64| parsed_codex(json!({"secondary":weekly_window(used)}), NOW);
    let delay = 7.0;
    let clock = std::cell::Cell::new(f64::NAN);
    let outcome = refresh_observed(
        &state,
        ID,
        NOW,
        || {
            clock.set(NOW + delay);
            clock.get()
        },
        || Some(weekly(40)),
    )
    .unwrap();
    assert_eq!(outcome, Refresh::Checked { ok: true });
    assert_eq!(
        f.cache()["secondary"]["observed_at"],
        NOW + delay,
        "the receipt, not the request"
    );
    let probe: Value =
        serde_json::from_slice(&fs::read(f.quota("cli-probe.json")).unwrap()).unwrap();
    assert_eq!(
        probe["checked_at"], NOW,
        "the cadence counts from the schedule"
    );
    assert!(checked_recently(&state, ID, NOW + delay));
    assert!(!checked_recently(&state, ID, NOW + REFRESH_AFTER_SECONDS));
    assert_eq!(journal_spans(&f), [(NOW, NOW + delay, 40.0)]);
    // A failed read has no response: no receipt is taken and nothing is journaled.
    let later = NOW + REFRESH_AFTER_SECONDS;
    let outcome = refresh_observed(&state, ID, later, || panic!("no response"), || None).unwrap();
    assert_eq!(outcome, Refresh::Checked { ok: false });
    assert_eq!(journal_spans(&f).len(), 1);
    // A receipt time before the request is the request (clock step, NaN).
    for (i, bad) in [later - 100.0, f64::NAN].into_iter().enumerate() {
        let at = later + (i as f64 + 1.0) * REFRESH_AFTER_SECONDS;
        refresh_observed(&state, ID, at, || bad, || Some(weekly(41 + i as u64))).unwrap();
        assert_eq!(journal_spans(&f).last().unwrap().0, at);
        assert_eq!(journal_spans(&f).last().unwrap().1, at);
        assert_eq!(f.cache()["secondary"]["observed_at"], at);
    }
}

fn parsed_codex(limits: Value, now: f64) -> Windows {
    parse_codex(&bucket_response(limits), now).unwrap()
}

/// Newer-cache precedence across a late or overlapping response. An entry the cache
/// holds from after the request was sent may be newer than the response's snapshot, so
/// the response never replaces it and is not journaled; one from before the request is
/// provably older and is replaced. The two sides of the boundary, and a response that
/// arrives after an entry newer than its own receipt.
#[test]
fn a_late_response_never_replaces_a_cache_entry_from_after_its_request_was_sent() {
    let f = Fixture::new();
    let state = f.state();
    refresh(&state, ID, NOW - 1000.0, || Some(Windows::new())).unwrap();
    let seed = |observed_at: f64| {
        let cache = json!({"seven_day":{"used":9.0,"resets_at":RESET,"observed_at":observed_at,"source":"cli"}});
        fs::write(f.quota("json"), cache.to_string()).unwrap();
        fs::set_permissions(f.quota("json"), fs::Permissions::from_mode(0o600)).unwrap();
    };
    let read = || Some(parsed(json!({"seven_day":{"used":50.0,"resets_at":RESET}})));
    // (cache observation time, whether the response may replace it): the request is
    // sent at NOW and received at NOW + 10.
    for (observed_at, replaced) in [
        (NOW - 5.0, true),
        (NOW, true),
        (NOW + 1.0, false),
        (NOW + 10.0, false),
        (NOW + 11.0, false),
    ] {
        seed(observed_at);
        let before = journal_spans(&f).len();
        // A fresh probe every time: the connection is due again.
        let _ = fs::remove_file(f.quota("cli-probe.json"));
        refresh_observed(&state, ID, NOW, || NOW + 10.0, read).unwrap();
        let cache = f.cache();
        assert_eq!(
            cache["seven_day"]["used"] == 50.0,
            replaced,
            "observed at {observed_at}"
        );
        assert_eq!(
            cache["seven_day"]["observed_at"],
            if replaced {
                json!(NOW + 10.0)
            } else {
                json!(observed_at)
            }
        );
        assert_eq!(
            journal_spans(&f).len(),
            before + usize::from(replaced),
            "observed at {observed_at}"
        );
    }
}

/// Review finding 3, the fence. The read was scheduled at `NOW`; while it looked for its
/// CLI a peer finished a probe of the same connection and released the lock. The
/// cadence is judged on a fresh clock once this reader holds the lock, so the peer's
/// brand-new probe is recent and no second provider read is made; a probe the clock has
/// not reached (a clock that stepped back) or one past the cadence is not. Bounded
/// exhaustive: every peer probe time against every clock movement.
#[test]
fn the_cadence_is_judged_on_a_fresh_clock_after_the_lock_is_taken() {
    let peers = [None, Some(NOW - 400.0), Some(NOW + 20.0), Some(NOW + 100.0)];
    let clocks = [
        NOW + 30.0,
        NOW,
        NOW - 50.0,
        NOW + REFRESH_AFTER_SECONDS + 1.0,
    ];
    for peer in peers {
        for clock in clocks {
            let f = Fixture::new();
            let state = f.state();
            refresh(&state, ID, NOW - 1000.0, || Some(Windows::new())).unwrap();
            match peer {
                Some(at) => {
                    fs::write(
                        f.quota("cli-probe.json"),
                        json!({"checked_at":at,"ok":true}).to_string(),
                    )
                    .unwrap();
                    fs::set_permissions(
                        f.quota("cli-probe.json"),
                        fs::Permissions::from_mode(0o600),
                    )
                    .unwrap();
                }
                None => {
                    let _ = fs::remove_file(f.quota("cli-probe.json"));
                }
            }
            // The lock-time clock is never before the time the read was scheduled.
            let lock_now = clock.max(NOW);
            let recent =
                peer.is_some_and(|at| (0.0..REFRESH_AFTER_SECONDS).contains(&(lock_now - at)));
            let started = std::cell::Cell::new(None);
            let label = format!("peer {peer:?} clock {clock}");
            let outcome = refresh_clocked(
                &state,
                ID,
                NOW,
                || clock,
                || false,
                |at| {
                    started.set(Some(at));
                    Some(parsed(json!({"seven_day":{"used":50.0,"resets_at":RESET}})))
                },
            )
            .unwrap();
            let probe: Value =
                serde_json::from_slice(&fs::read(f.quota("cli-probe.json")).unwrap()).unwrap();
            if recent {
                assert_eq!(outcome, Refresh::Fresh, "{label}");
                assert_eq!(started.get(), None, "no provider read: {label}");
                assert_eq!(
                    probe["checked_at"],
                    peer.unwrap(),
                    "the peer's probe stands: {label}"
                );
                assert!(
                    f.cache().get("seven_day").is_none(),
                    "nothing published: {label}"
                );
            } else {
                assert_eq!(outcome, Refresh::Checked { ok: true }, "{label}");
                assert_eq!(
                    started.get(),
                    Some(lock_now),
                    "the request starts at the lock: {label}"
                );
                assert_eq!(probe["checked_at"], lock_now, "{label}");
                assert_eq!(
                    f.cache()["seven_day"]["observed_at"],
                    clock.max(lock_now),
                    "{label}"
                );
            }
        }
    }
}

/// A read its host cut short (shutdown) observed nothing: it is `Abandoned`, leaves no
/// probe and so does not hold the next reader (this process or another) off for the
/// cadence; a read that failed on its own is still a recorded failed check.
#[test]
fn a_read_cut_short_by_its_host_leaves_no_probe_behind() {
    let f = Fixture::new();
    let state = f.state();
    refresh(&state, ID, NOW - 1000.0, || Some(Windows::new())).unwrap();
    let _ = fs::remove_file(f.quota("cli-probe.json"));
    let cut = refresh_clocked(&state, ID, NOW, || NOW, || true, |_| None).unwrap();
    assert_eq!(cut, Refresh::Abandoned);
    assert!(!f.quota("cli-probe.json").exists());
    assert!(!checked_recently(&state, ID, NOW));
    let failed = refresh_clocked(&state, ID, NOW, || NOW, || false, |_| None).unwrap();
    assert_eq!(failed, Refresh::Checked { ok: false });
    assert!(checked_recently(&state, ID, NOW));
    // An answer that arrived anyway is kept, whatever the host wanted.
    let _ = fs::remove_file(f.quota("cli-probe.json"));
    let kept = refresh_clocked(
        &state,
        ID,
        NOW,
        || NOW,
        || true,
        |_| Some(parsed(json!({"seven_day":{"used":50.0,"resets_at":RESET}}))),
    )
    .unwrap();
    assert_eq!(kept, Refresh::Checked { ok: true });
    assert_eq!(f.cache()["seven_day"]["used"], 50.0);
}

/// Review finding 3, the merge. A response that is a recognized window snapshot says
/// the windows it omits are gone, but never for an entry the cache holds from after the
/// request was sent: that one may be newer than the snapshot (a late peer, a clock that
/// stepped back). Both sides of the boundary, for a window the response omits, one it
/// supplies, and an entry of another source.
#[test]
fn a_newer_cache_window_the_response_omits_is_not_removed() {
    // (observed_at relative to the request time NOW, source, whether it is removed)
    let cases = [
        (-5.0, "cli", true),
        (0.0, "cli", true),
        (1.0, "cli", false),
        (10.0, "cli", false),
        (11.0, "cli", false),
        (-5.0, "event", false),
        (1.0, "event", false),
    ];
    for backwards in [false, true] {
        for (offset, source, removed) in cases {
            let f = Fixture::new();
            let state = f.state();
            refresh(&state, ID, NOW - 1000.0, || Some(Windows::new())).unwrap();
            let cache = json!({
                "seven_day_fable":{"used":9.0,"resets_at":RESET,"observed_at":NOW + offset,"source":source},
                "seven_day":{"used":9.0,"resets_at":RESET,"observed_at":NOW - 5.0,"source":"cli"}
            });
            fs::write(f.quota("json"), cache.to_string()).unwrap();
            fs::set_permissions(f.quota("json"), fs::Permissions::from_mode(0o600)).unwrap();
            let _ = fs::remove_file(f.quota("cli-probe.json"));
            // The response names only `seven_day`.
            let read = || Some(parsed(json!({"seven_day":{"used":50.0,"resets_at":RESET}})));
            if backwards {
                // A clock that stepped back: the request is taken as `NOW`.
                refresh_clocked(&state, ID, NOW, || NOW - 100.0, || false, |_| read()).unwrap();
            } else {
                refresh_observed(&state, ID, NOW, || NOW + 10.0, read).unwrap();
            }
            let label = format!("observed {offset:+} source {source} backwards {backwards}");
            assert_eq!(
                f.cache().get("seven_day_fable").is_none(),
                removed,
                "{label}"
            );
            assert_eq!(
                f.cache()["seven_day"]["used"],
                50.0,
                "the supplied window is installed: {label}"
            );
        }
    }
}
