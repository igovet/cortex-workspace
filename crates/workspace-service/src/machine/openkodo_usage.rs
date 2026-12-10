//! OpenKodo subscription observations, independent of engine token and wallet accounting.
use super::config_action::opencode_engine::{
    provider_id, read_native_owner_configuration, substitute,
};
use crate::{
    config_read_model::{usage_refresh::write_private, usage_windows},
    native_routes::{read, RouteEnvironment},
};
use cortex_core::store::locks::{private_directory, AccessLock};
use reqwest::{header, Client, StatusCode, Url};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime},
};

#[cfg(test)]
#[path = "openkodo_usage_tests.rs"]
pub(crate) mod tests;

const ENDPOINT: &str = "https://api.openkodo.ai/api/plugin/usage";
const POLL: f64 = 60.0;
const MAX_AGE: f64 = 180.0;
const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_BODY: usize = 64 * 1024;
const TARGET_PREFIX: &str = "openkodo:";
const WINDOWS: [(&str, &str, &str, u64); 3] = [
    ("monthly", "plan_used_pct", "period_end", 0),
    ("five_hour", "window_5h_used_pct", "resets_5h_at", 300),
    ("seven_day", "window_7d_used_pct", "resets_7d_at", 10080),
];

fn trusted_base(s: &str) -> bool {
    Url::parse(s).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api.openkodo.ai")
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

pub(crate) struct Provider {
    pub id: String,
    credential: Option<Credential>,
    /// Why no credential exists: the setup is outside what the reader supports, or no key
    /// is stored for it. Never carries a value.
    missing: &'static str,
}
struct Credential {
    // No Debug, serde or error forwarding: only the request's sensitive header sees this value.
    bearer: header::HeaderValue,
    target: String,
}
impl Credential {
    fn new(key: &str) -> Option<Self> {
        // Do not turn arbitrary file content, OAuth or another provider's key into a Bearer value.
        let token = key.strip_prefix("ok_live_")?;
        if token.is_empty()
            || token.len() > 512
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        let mut bearer = header::HeaderValue::from_str(&format!("Bearer {key}")).ok()?;
        bearer.set_sensitive(true);
        // Only private cache filenames contain this digest. Exact-key aliases of this
        // fixed origin share a cadence and an account observation.
        let mut hash = Sha256::new();
        hash.update(ENDPOINT.as_bytes());
        hash.update([0]);
        hash.update(key.as_bytes());
        Some(Self {
            bearer,
            target: format!("{TARGET_PREFIX}{:x}", hash.finalize()),
        })
    }
}

/// Read the native OpenCode 2 global layer using the existing catalogue parser.
/// ACP disables project config and launches with an allowlisted
/// environment; do not treat a service-only secret env var as an ACP credential.
/// Dynamically authored plugin routes are not read.
///
/// Key lookup (owner-approved 2026-12-10), following OpenCode's own connection order
/// (stored credential, then the provider's `env` names, in the order listed): a plain
/// `apiKey` in the provider configuration; otherwise the provider id's stored API-key
/// credential in OpenCode 2's SQLite `credential` table
/// (`$XDG_DATA_HOME/opencode/opencode.db`, read-only); otherwise the `type: "api"` entry in
/// the legacy `$XDG_DATA_HOME/opencode/auth.json`; otherwise the first non-empty
/// variable of the provider's `env` list in the service's own process environment.
/// The key is only ever sent to the fixed `ENDPOINT` (https, `api.openkodo.ai`), never to
/// a configured URL, so a plugin or system config that rewrites OpenCode's route cannot
/// redirect it; the provider's configured `baseURL` must still be that verified host.
pub(crate) fn providers(home: &Path) -> Vec<Provider> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    providers_with(home, &data, &|name| std::env::var(name).ok())
}

fn providers_with(
    home: &Path,
    data: &Path,
    environ: &dyn Fn(&str) -> Option<String>,
) -> Vec<Provider> {
    let dir = home.join(".config/opencode");
    let (config, problems) = read_native_owner_configuration(&dir);
    if !problems.is_empty() {
        return vec![];
    }
    extract(&config, home, &dir, data, environ)
}

/// A stored API-key credential of integration `id`, in OpenCode 2's selection order: the
/// active credential first, otherwise the newest. OpenCode 2 keeps credentials in the
/// `credential` table of `$XDG_DATA_HOME/opencode/opencode.db` (`value` is JSON
/// `{"type":"key","key":...}`). The database is opened read-only with a short busy timeout and
/// only that table's `value` of this one integration is read. Any failure yields `None` and is
/// never reported, so no error can carry a value.
fn database_key(data: &Path, id: &str) -> Option<String> {
    use rusqlite::{Connection, OpenFlags};
    let path = data.join("opencode/opencode.db");
    // A regular file only; never follow a link out of the data directory.
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.busy_timeout(Duration::from_millis(250)).ok()?;
    let mut statement = conn
        .prepare(
            "SELECT value FROM credential \
             WHERE (integration_id = ?1 OR (integration_id IS NULL AND connector_id = ?1)) \
               AND length(value) <= 65536 \
             ORDER BY COALESCE(active, 0) DESC, time_created DESC, id DESC LIMIT 16",
        )
        .ok()?;
    let mut rows = statement.query([id]).ok()?;
    while let Ok(Some(row)) = rows.next() {
        let Ok(raw) = row.get::<_, String>(0) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if matches!(value["type"].as_str(), Some("key" | "api")) {
            if let Some(key) = value["key"].as_str() {
                return Some(key.to_owned());
            }
        }
    }
    None
}

/// The `type: "api"` key of `id` in OpenCode's legacy credential file; nothing else is read.
fn stored_key(data: &Path, id: &str) -> Option<String> {
    use std::io::Read;
    let mut raw = Vec::new();
    std::fs::File::open(data.join("opencode/auth.json"))
        .ok()?
        .take(1024 * 1024)
        .read_to_end(&mut raw)
        .ok()?;
    let entry = serde_json::from_slice::<Value>(&raw).ok()?;
    let entry = entry.get(id)?;
    (entry["type"] == "api")
        .then(|| entry["key"].as_str().map(str::to_owned))
        .flatten()
}

/// The provider's option object. OpenCode 2's native `providers.<id>` accepts the endpoint
/// settings under `settings` or `options`; both are merged, and a key present in both with
/// different values is ambiguous. The legacy `provider.<id>` table uses `options` only.
fn option_map(table: &str, provider: &Value) -> Option<Map<String, Value>> {
    let object = |name: &str| match provider.get(name) {
        None => Some(None),
        Some(v) => v.as_object().map(Some),
    };
    let options = object("options")?;
    if table == "provider" {
        return options.cloned();
    }
    let settings = object("settings")?;
    let mut merged = Map::new();
    for source in [settings, options].into_iter().flatten() {
        for (k, v) in source {
            if merged
                .insert(k.clone(), v.clone())
                .is_some_and(|old| old != *v)
            {
                return None;
            }
        }
    }
    (!merged.is_empty()).then_some(merged)
}

fn environment_key(
    provider: &Value,
    environ: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    provider["env"]
        .as_array()?
        .iter()
        .take(16)
        .filter_map(Value::as_str)
        .filter(|n| {
            !n.is_empty()
                && n.len() <= 128
                && !n.starts_with(|c: char| c.is_ascii_digit())
                && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .find_map(|name| environ(name).filter(|v| !v.is_empty()))
}

fn extract(
    config: &Map<String, Value>,
    home: &Path,
    dir: &Path,
    data: &Path,
    environ: &dyn Fn(&str) -> Option<String>,
) -> Vec<Provider> {
    fn list<'a>(config: &'a Map<String, Value>, key: &str) -> Option<Option<&'a Vec<Value>>> {
        match config.get(key) {
            None => Some(None),
            Some(v) => {
                Some(Some(v.as_array().filter(|a| {
                    a.iter().all(|v| v.as_str().is_some_and(provider_id))
                })?))
            }
        }
    }
    let (Some(allow), Some(deny)) = (
        list(config, "enabled_providers"),
        list(config, "disabled_providers"),
    ) else {
        return vec![];
    };
    let tables = ["providers", "provider"];
    if tables
        .iter()
        .any(|t| config.get(*t).is_some_and(|v| !v.is_object()))
    {
        return vec![];
    }
    let mut matched = Vec::new();
    for table in tables {
        let Some(entries) = config.get(table).and_then(Value::as_object) else {
            continue;
        };
        for (id, provider) in entries {
            if !provider_id(id)
                || deny.is_some_and(|a| a.iter().any(|v| v == id))
                || allow.is_some_and(|a| !a.iter().any(|v| v == id))
                // No guess about keys or options across conflicting legacy/native entries.
                || config.get(if table == "provider" { "providers" } else { "provider" })
                    .is_some_and(|v| v.get(id).is_some())
            {
                continue;
            }
            let options = option_map(table, provider);
            if provider.get("enabled") == Some(&Value::Bool(false))
                || !options
                    .as_ref()
                    .and_then(|o| o.get("baseURL")?.as_str())
                    .is_some_and(trusted_base)
            {
                continue;
            }
            // Only a supported OpenAI-compatible provider with ordinary config auth.
            // Provider/model header, transport and endpoint overrides are not inferred.
            let package = if table == "providers" {
                provider["package"] == "@opencode/ai/providers/openai-compatible"
                    || provider["package"] == "@opencode/ai/providers/openai"
            } else {
                provider["npm"] == "@ai-sdk/openai-compatible"
                    || provider["npm"] == "@ai-sdk/openai"
            };
            let safe_setting = |key: &str| matches!(key, "apiKey" | "baseURL" | "timeout" | "name");
            let overrides = provider.get("headers").is_some()
                || provider.get("api").is_some()
                || options
                    .as_ref()
                    .is_none_or(|o| o.keys().any(|k| !safe_setting(k)))
                || provider.get("models").is_some_and(|v| {
                    v.as_object()
                        .is_none_or(|models| models.values().any(has_model_override))
                });
            let supported = package && !overrides;
            let credential = if supported {
                match options.as_ref().and_then(|o| o.get("apiKey")?.as_str()) {
                    Some(raw) => {
                        if raw.contains("{env:") {
                            None
                        } else {
                            substitute(raw, home, dir, &BTreeMap::new())
                                .ok()
                                .and_then(|key| Credential::new(&key))
                        }
                    }
                    None => database_key(data, id)
                        .or_else(|| stored_key(data, id))
                        .or_else(|| environment_key(provider, environ))
                        .and_then(|key| Credential::new(&key)),
                }
            } else {
                None
            };
            matched.push(Provider {
                id: id.clone(),
                credential,
                missing: if supported {
                    "sign_in_needed"
                } else {
                    "config_unsupported"
                },
            });
        }
    }
    matched.sort_by(|a, b| a.id.cmp(&b.id));
    matched
}

fn has_model_override(model: &Value) -> bool {
    model.as_object().is_none_or(|m| {
        m.iter().any(|(name, value)| match name.as_str() {
            // OpenCode 2 lists variants as `[{"id":..,"body":{..}}]`: a named set of extra
            // request-body fields, which cannot move the endpoint or add headers. The
            // legacy table keeps them as an object of model-shaped entries.
            "variants" => match value {
                Value::Array(list) => list.iter().any(|v| {
                    v.as_object().is_none_or(|v| {
                        v.iter().any(|(k, x)| match k.as_str() {
                            "id" | "name" | "description" => !x.is_string(),
                            "body" => !x.is_object(),
                            _ => true,
                        })
                    })
                }),
                _ => value
                    .as_object()
                    .is_none_or(|v| v.values().any(has_model_override)),
            },
            "api" | "provider" | "settings" | "options" | "headers" | "apiKey" | "baseURL"
            | "package" | "npm" | "transport" | "endpoint" => true,
            _ => false,
        })
    })
}

pub(crate) fn active_connection(record: &Value) -> bool {
    record["engine"] == "opencode"
        && record["qualified"] == true
        && record["state"] == "configured"
        && record["auth_mode"] == "native_account"
}

pub(crate) fn targets(env: &RouteEnvironment, registry: &Value) -> Vec<Provider> {
    if !registry["connections"]
        .as_object()
        .is_some_and(|r| r.values().any(active_connection))
    {
        return vec![];
    }
    providers(&env.home)
}

impl Provider {
    pub(crate) fn target(&self) -> Option<&str> {
        self.credential.as_ref().map(|c| c.target.as_str())
    }
    pub(crate) fn windows(&self, state: &Path, now: f64) -> Value {
        let Some(cache) = self
            .credential
            .as_ref()
            .and_then(|c| cached(state, &c.target))
        else {
            return json!({});
        };
        if !cache["observed_at"]
            .as_f64()
            .is_some_and(|at| (0.0..MAX_AGE).contains(&(now - at)))
        {
            return json!({});
        }
        // Filter each window independently. The cache's scheduling metadata never
        // reaches the settings/Routing projection.
        Value::Object(
            WINDOWS
                .into_iter()
                .filter_map(|(name, _, _, _)| {
                    let item = &cache["windows"][name];
                    item["resets_at"].as_f64().filter(|at| *at > now)?;
                    percent(&item["used"])?;
                    Some((name.into(), item.clone()))
                })
                .collect(),
        )
    }
    /// Why no window is shown: `sign_in_needed` (no usable key, or the provider rejected
    /// it), `config_unsupported` (the OpenCode provider setup is not one this reader may
    /// send a key for) or `provider_error` (the request or its response failed). `None`
    /// while a window is reported, or before the first attempt has finished.
    pub(crate) fn status(&self, state: &Path, now: f64) -> Option<&'static str> {
        let Some(credential) = &self.credential else {
            return Some(self.missing);
        };
        if self
            .windows(state, now)
            .as_object()
            .is_some_and(|w| !w.is_empty())
        {
            return None;
        }
        match cached(state, &credential.target)?["status"].as_str()? {
            "sign_in_needed" => Some("sign_in_needed"),
            "provider_error" => Some("provider_error"),
            _ => None,
        }
    }
    pub(crate) fn usage_record(&self, state: &Path, now: f64) -> Value {
        let mut record = json!({
            "id":self.id,"engine":"openkodo",
            "windows":usage_windows("openkodo", &self.windows(state, now), now)
        });
        if let Some(status) = self.status(state, now) {
            record["status"] = json!(status);
        }
        record
    }
}

fn cache_path(state: &Path, target: &str) -> PathBuf {
    let suffix = target
        .strip_prefix(TARGET_PREFIX)
        .expect("internal OpenKodo target");
    state
        .join("cortex/quota/openkodo")
        .join(format!("{suffix}.json"))
}
fn cached(state: &Path, target: &str) -> Option<Value> {
    read(&cache_path(state, target), true)
        .ok()
        .flatten()
        .filter(Value::is_object)
}
pub(super) fn is_target(id: &str) -> bool {
    id.starts_with(TARGET_PREFIX)
}
fn not_due(cache: &Value, now: f64) -> bool {
    cache["next_at"].as_f64().is_some_and(|at| now < at)
}
pub(super) fn due(state: &Path, target: &str, now: f64) -> bool {
    !cached(state, target).is_some_and(|cache| not_due(&cache, now))
}
fn now() -> Option<f64> {
    Some(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_secs_f64(),
    )
}

pub(super) fn refresh(env: &RouteEnvironment, provider: &Provider, stop: &AtomicBool) {
    if let Some(credential) = &provider.credential {
        let _ = refresh_with(&env.state, &credential.target, now, || {
            if stop.load(Ordering::SeqCst) {
                return Observed::Aborted;
            }
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return Observed::Failed;
            };
            runtime.block_on(async {
                let Some(client) = client(true) else {
                    return Observed::Failed;
                };
                fetch(&client, ENDPOINT, &credential.bearer).await
            })
        });
    }
}

fn refresh_with(
    state: &Path,
    target: &str,
    clock: impl Fn() -> Option<f64>,
    get: impl FnOnce() -> Observed,
) -> Option<()> {
    for sub in ["cortex", "cortex/quota", "cortex/quota/openkodo"] {
        private_directory(&state.join(sub), true).ok()?;
    }
    let path = cache_path(state, target);
    let _lock =
        AccessLock::acquire(&path.with_extension("lock"), true, true, Duration::ZERO).ok()?;
    let start = clock()?;
    let mut cache = read(&path, true).ok()?.unwrap_or(json!({}));
    if !cache.is_object() || not_due(&cache, start) {
        return None;
    }
    // Reserve the cadence before sending, including crash/timeout/failure paths.
    cache["next_at"] = json!(start + POLL);
    write_private(&path, &cache).ok()?;
    let result = get();
    let received = clock()?.max(start);
    match result {
        Observed::Windows(windows) => {
            // The plan name is kept for the concurrency limit it implies, even when
            // no window of this response is usable.
            if let Some(plan) = plan_name(&windows) {
                cache["plan"] = json!(plan);
            }
            match parse(&windows, received).filter(|w| !w.is_empty()) {
                Some(windows) => {
                    cache["windows"] = Value::Object(windows);
                    cache["observed_at"] = json!(received);
                    cache.as_object_mut()?.remove("status");
                }
                None => cache["status"] = json!("provider_error"),
            }
        }
        Observed::Backoff(seconds) => {
            cache["next_at"] = json!((received + seconds).max(start + POLL));
        }
        Observed::SignIn => cache["status"] = json!("sign_in_needed"),
        Observed::Failed => cache["status"] = json!("provider_error"),
        Observed::Aborted => return None,
    }
    write_private(&path, &cache).ok()
}

fn client(https_only: bool) -> Option<Client> {
    // reqwest's no-provider feature uses the application's rustls crypto provider.
    // Install ring before the first construction unless another initializer won.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    Client::builder()
        .https_only(https_only)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .ok()
}
enum Observed {
    Windows(Value),
    Backoff(f64),
    /// The provider answered 401 or 403: the stored key is not accepted.
    SignIn,
    Failed,
    /// The service is stopping; nothing was asked and nothing is recorded.
    Aborted,
}
fn retry_seconds(header: &header::HeaderValue, received: SystemTime) -> Option<f64> {
    let text = header.to_str().ok()?;
    if !text.is_empty() && text.bytes().all(|v| v.is_ascii_digit()) {
        // Overflow is a huge interval, not grounds for early retry.
        return Some(text.parse::<u64>().unwrap_or(u64::MAX) as f64);
    }
    Some(
        httpdate::parse_http_date(text)
            .ok()?
            .duration_since(received)
            .unwrap_or_default()
            .as_secs_f64(),
    )
}
async fn fetch(client: &Client, url: &str, bearer: &header::HeaderValue) -> Observed {
    let Ok(mut response) = client
        .get(url)
        .header(header::AUTHORIZATION, bearer.clone())
        .send()
        .await
    else {
        return Observed::Failed;
    };
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        return Observed::Backoff(
            response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|h| retry_seconds(h, SystemTime::now()))
                .unwrap_or(POLL),
        );
    }
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Observed::SignIn;
    }
    if response.status() != StatusCode::OK
        || response
            .content_length()
            .is_some_and(|n| n > MAX_BODY as u64)
    {
        return Observed::Failed;
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_BODY - body.len() => {
                body.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return Observed::Failed,
        }
    }
    serde_json::from_slice(&body).map_or(Observed::Failed, Observed::Windows)
}
/// The account's plan name from a usage response (`Go`, `Pro`, ...): short, plain text.
fn plan_name(response: &Value) -> Option<String> {
    let plan = response["plan"].as_str()?.trim();
    (response["api_version"].as_u64() == Some(1)
        && !plan.is_empty()
        && plan.len() <= 32
        && plan.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-'))
    .then(|| plan.to_owned())
}

/// The last plan name the usage reader observed for OpenCode provider `id`.
pub(crate) fn plan(env: &RouteEnvironment, id: &str) -> Option<String> {
    let providers = providers(&env.home);
    let target = providers.iter().find(|p| p.id == id)?.target()?.to_owned();
    cached(&env.state, &target)?["plan"].as_str().map(str::to_owned)
}

fn percent(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| (0.0..=100.0).contains(n))
}
fn parse(response: &Value, at: f64) -> Option<Map<String, Value>> {
    if response["api_version"].as_u64() != Some(1) {
        return None;
    }
    Some(
        WINDOWS
            .into_iter()
            .filter_map(|(name, used, reset, minutes)| {
                let used = percent(&response[used])?;
                let reset = crate::native_routes::quota::timestamp(response[reset].as_str()?)?;
                let max = if minutes == 0 {
                    32.0 * 86400.0
                } else {
                    minutes as f64 * 60.0 + POLL
                };
                if !(0.0 < reset - at && reset - at <= max) {
                    return None;
                }
                let mut item = json!({"used":used,"resets_at":reset,"observed_at":at});
                if minutes > 0 {
                    item["window_minutes"] = json!(minutes);
                }
                Some((name.into(), item))
            })
            .collect(),
    )
}
