//! The owner setup commands of `cortex-owner-tools`. Every command prints one
//! JSON document (sorted keys, two-space indent) on success; a refusal prints
//! `error: ...` on stderr and exits 1. Nothing here runs an interpreter.
//!
//! `init-storage`, `status`, `validate-connection`, `add-connection`,
//! `install-engine`, `add-opencode-connection`, `refresh-catalog` and
//! `pin-route` are thin wrappers over the native settings API (`config`).
use crate::config::{self, Environment};
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

type Res<T> = Result<T, String>;

pub const COMMANDS: [&str; 8] = [
    "status",
    "init-storage",
    "validate-connection",
    "add-connection",
    "install-engine",
    "add-opencode-connection",
    "refresh-catalog",
    "pin-route",
];


fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    text
}

/// Run one setup command; `None` when `command` is not one of them.
pub fn run(command: &str, argv: &[String]) -> Option<(String, i32)> {
    if !COMMANDS.contains(&command) {
        return None;
    }
    Some(match dispatch(command, argv) {
        Ok(value) => (pretty(&value), 0),
        Err(message) => {
            eprintln!("error: {message}");
            (String::new(), 1)
        }
    })
}

fn dispatch(command: &str, argv: &[String]) -> Res<Value> {
    let source = default_source_root();
    match command {
        "status" => {
            no_flags(argv)?;
            status()
        }
        "init-storage" => {
            no_flags(argv)?;
            init_storage(&source)
        }
        "validate-connection" => {
            let flags = Flags::parse(argv, &["--connection"], &[])?;
            let id = flags.required("--connection")?;
            let revision = connections_revision(&source)?;
            api(
                &source,
                json!({"surface":"connections","action":"update","operation":"validate",
                       "connection_id":id,"expected_revision":revision}),
            )
        }
        "add-connection" => add_connection(&source, argv),
        "install-engine" => {
            let flags = Flags::parse(argv, &["--engine"], &[])?;
            api(
                &source,
                json!({"surface":"connections","action":"install_engine","engine":flags.required("--engine")?}),
            )
        }
        "add-opencode-connection" => {
            let flags = Flags::parse(argv, &["--binary", "--name"], &[])?;
            let mut request = json!({"surface":"connections","action":"onboard_opencode",
                "explicit_opt_in":true,"expected_revision":connections_revision(&source)?});
            if let Some(binary) = flags.get("--binary") {
                request["binary"] = json!(binary);
            }
            if let Some(name) = flags.get("--name") {
                request["name"] = json!(name);
            }
            api(&source, request)
        }
        "refresh-catalog" => {
            let flags = Flags::parse(argv, &["--workspace"], &[])?;
            let mut request = json!({"surface":"route_catalog","action":"refresh"});
            if let Some(path) = flags.path("--workspace")? {
                request["project"] = json!(path);
            }
            api(&source, request)
        }
        "pin-route" => pin_route(&source, argv),
        _ => Err("unknown command".into()),
    }
}

// ---------------------------------------------------------------- arguments

struct Flags {
    values: BTreeMap<String, String>,
    switches: Vec<String>,
}
impl Flags {
    fn parse(argv: &[String], valued: &[&str], switches: &[&str]) -> Res<Self> {
        let mut flags = Self {
            values: BTreeMap::new(),
            switches: vec![],
        };
        let mut it = argv.iter();
        while let Some(arg) = it.next() {
            if switches.contains(&arg.as_str()) {
                flags.switches.push(arg.clone());
            } else if valued.contains(&arg.as_str()) {
                let Some(value) = it.next() else {
                    return Err(format!("{arg} needs a value"));
                };
                if flags.values.insert(arg.clone(), value.clone()).is_some() {
                    return Err(format!("{arg} was given twice"));
                }
            } else {
                return Err(format!("unrecognized argument {arg:?}"));
            }
        }
        Ok(flags)
    }
    fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }
    fn required(&self, name: &str) -> Res<String> {
        self.get(name)
            .map(str::to_owned)
            .ok_or_else(|| format!("{name} is required"))
    }
    fn path(&self, name: &str) -> Res<Option<PathBuf>> {
        match self.get(name) {
            None => Ok(None),
            Some(p) if p.starts_with('/') && !p.contains('\0') => Ok(Some(PathBuf::from(p))),
            Some(_) => Err(format!("{name} must be an absolute path")),
        }
    }
}
fn no_flags(argv: &[String]) -> Res<()> {
    Flags::parse(argv, &[], &[]).map(|_| ())
}

// ------------------------------------------------------------------- roots

/// This checkout (the compiled-in manifest location), the default payload
/// root exactly as `cortex-acp` itself resolves it.
fn default_source_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.canonicalize().unwrap_or(root)
}
fn environment(runtime_root: &Path) -> Environment {
    let mut environment = Environment::from_process();
    environment.runtime_root = Some(runtime_root.display().to_string());
    environment
}

/// The channel's owner config and state roots (`<config>/cortex`, `<state>/cortex`).
fn owner_roots(runtime_root: &Path) -> Res<(PathBuf, PathBuf)> {
    config::owner_roots(&environment(runtime_root))
        .ok_or_else(|| "HOME and the XDG roots must be absolute paths".to_string())
}

// --------------------------------------------------------- private storage

/// One user-owned, non-symlinked 0700 directory; created when `create`.
fn private_directory(path: &Path, create: bool) -> Res<PathBuf> {
    let info = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Err(format!(
                    "required directory does not exist: {}",
                    path.display()
                ));
            }
            // A concurrent creator may win; its folder gets the checks below.
            match DirBuilder::new().mode(0o700).create(path) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(format!(
                        "cannot create private directory {}: {e}",
                        path.display()
                    ))
                }
                _ => {}
            }
            fs::symlink_metadata(path).map_err(|e| e.to_string())?
        }
        Err(e) => return Err(format!("cannot inspect directory {}: {e}", path.display())),
    };
    if info.file_type().is_symlink() || !info.is_dir() {
        return Err(format!(
            "refusing symlinked or non-directory private path: {}",
            path.display()
        ));
    }
    if info.uid() != unsafe { libc::geteuid() } {
        return Err(format!(
            "private directory is not owned by the current user: {}",
            path.display()
        ));
    }
    if info.mode() & 0o7777 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot secure private directory {}: {e}", path.display()))?;
    }
    let info = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if info.mode() & 0o7777 != 0o700 || info.file_type().is_symlink() {
        return Err(format!(
            "private directory is not owner-only: {}",
            path.display()
        ));
    }
    Ok(path.to_path_buf())
}
/// `private_directory` for a path whose missing ancestors are created 0700.
fn private_directory_all(path: &Path) -> Res<PathBuf> {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }
    private_directory(path, true)
}
// ---------------------------------------------------------- storage / status

/// Ensure the owner-private roots and install the absent default preset.
fn init_storage(runtime: &Path) -> Res<Value> {
    let (config_root, state_root) = owner_roots(runtime)?;
    private_directory_all(&config_root)?;
    private_directory_all(&state_root)?;
    let routing = api(
        runtime,
        json!({"surface":"default_preset","action":"apply_default_preset"}),
    )?;
    Ok(json!({
        "config_root": config_root.display().to_string(),
        "state_root": state_root.display().to_string(),
        "routing": routing,
    }))
}

/// One settings-API request: its result, or the refusal as text.
fn api(runtime: &Path, mut request: Value) -> Res<Value> {
    request["api_version"] = json!(1);
    let (stdout, _code) = config::execute(request.to_string().as_bytes(), &environment(runtime));
    let answer: Value = serde_json::from_str(&stdout)
        .map_err(|_| "the native configuration API did not answer".to_string())?;
    if answer["ok"] == true {
        return Ok(answer["result"].clone());
    }
    let error = &answer["error"];
    Err(format!(
        "{}: {}",
        error["code"].as_str().unwrap_or("configuration_error"),
        error["message"]
            .as_str()
            .unwrap_or("The request was refused.")
    ))
}
fn connections_revision(runtime: &Path) -> Res<String> {
    api(runtime, json!({"surface":"connections","action":"read"}))?["revision"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "the connections read returned no revision".into())
}

fn status() -> Res<Value> {
    let source = default_source_root();
    let (config_root, state_root) = owner_roots(&source)?;
    let mut out = Map::new();
    out.insert(
        "storage".into(),
        json!({"config_root":config_root.display().to_string(),
               "state_root":state_root.display().to_string()}),
    );
    for (key, request) in [
        (
            "connections",
            json!({"surface":"connections","action":"read"}),
        ),
        (
            "discovered_engines",
            json!({"surface":"connections","action":"discover_connections"}),
        ),
        (
            "user_defaults",
            json!({"surface":"user_defaults","action":"read"}),
        ),
    ] {
        match api(&source, request) {
            Ok(value) => {
                out.insert(key.into(), value);
            }
            Err(error) => {
                out.insert(format!("{key}_error"), json!(error));
            }
        }
    }
    Ok(Value::Object(out))
}

fn add_connection(source: &Path, argv: &[String]) -> Res<Value> {
    if argv.iter().any(|a| {
        matches!(
            a.as_str(),
            "--api-key-file" | "--api-key-stdin" | "--install-record"
        )
    }) {
        return Err("API-key connections and install records are not offered by the Rust setup; \
            install the pinned adapter with `install-engine` and register its native account with `add-connection --engine ENGINE`."
            .into());
    }
    let flags = Flags::parse(argv, &["--engine"], &[])?;
    api(
        source,
        json!({"surface":"connections","action":"onboard_connection",
               "engine":flags.required("--engine")?,"explicit_opt_in":true,
               "expected_revision":connections_revision(source)?}),
    )
}

/// Pin one catalog route as the user-default route (native catalog only: a
/// route exists once a real engine session observed it, see `refresh-catalog`).
fn pin_route(source: &Path, argv: &[String]) -> Res<Value> {
    let flags = Flags::parse(argv, &["--connection", "--model"], &[])?;
    let (connection, model) = (flags.required("--connection")?, flags.required("--model")?);
    let catalog = api(source, json!({"surface":"route_catalog","action":"read"}))?;
    let route = catalog["routes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["connection_id"] == connection && r["model"] == model)
        .ok_or_else(|| {
            format!("no catalog route for connection {connection:?} and model {model:?}; run refresh-catalog first")
        })?;
    let route_id = route["route_id"].clone();
    let read = api(source, json!({"surface":"user_defaults","action":"read"}))?;
    let mut defaults = read["defaults"].as_object().cloned().unwrap_or_default();
    defaults.remove("coordinator");
    defaults.insert("route_id".into(), route_id.clone());
    defaults.insert("route_connection_id".into(), json!(connection));
    defaults.insert("route_model".into(), json!(model));
    defaults.insert("parameters".into(), json!({}));
    let mut request = json!({"surface":"user_defaults","action":"update",
        "expected_revision":read["revision"],"defaults":defaults});
    if let Some(ceiling) = read.get("ceiling").filter(|c| c.is_object()) {
        request["ceiling"] = ceiling.clone();
    }
    api(source, request)?;
    Ok(json!({"route_id":route_id,"connection_id":connection,"model":model}))
}

