//! No-paid native journey fixtures; only disposable installed systemd containers.

use super::channel::Channel;
use super::input::{Input, Node, TASK_COMPOSER};
use super::util::*;
use crate::json::{dumps, Format, Res, Value};
use cortex_core::{
    store::{journal, OpenMode, Store},
    CoreError, CoreResult,
};
use rusqlite::{
    fallible_iterator::FallibleIterator, ffi, types::ValueRef, Batch, Connection, OpenFlags,
};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(crate) const GENERAL_WORKER_READY_QUERY: &str =
    "SELECT EXISTS(SELECT 1 FROM delegation_provisioning
     WHERE role_id='worker-general' AND status='ready'
     AND task_id=(SELECT task_id FROM runtime_tasks ORDER BY rowid DESC LIMIT 1))";

fn digest(value: &Value) -> String {
    sha_bytes(canon(value).as_bytes())
}

fn write_json(path: &Path, value: &Value) -> Res<()> {
    let text = dumps(
        value,
        &Format {
            sort_keys: false,
            ensure_ascii: true,
            indent: None,
            compact: false,
        },
    )?;
    write(path, &text)?;
    chmod(path, 0o600)
}

pub fn prepare(home: &Path, channel: &Channel, name: &str, scenario: &str) -> Res<PathBuf> {
    super::require_container(false)?;
    prepare_with(home, channel, name, scenario, "/harness/native-fake-engine")
}

/// The same disposable account configuration for any container, with the no-paid peer at `engine`.
pub fn prepare_with(
    home: &Path,
    channel: &Channel,
    name: &str,
    scenario: &str,
    engine: &str,
) -> Res<PathBuf> {
    prepare_route(
        home,
        channel,
        name,
        scenario,
        engine,
        "codex-acp",
        "desktop-auto",
    )
}

pub(super) fn prepare_route(
    home: &Path,
    channel: &Channel,
    name: &str,
    scenario: &str,
    engine: &str,
    adapter: &str,
    entry: &str,
) -> Res<PathBuf> {
    chmod(home, 0o700)?;
    let root = home.join(name);
    std::fs::create_dir(&root).map_err(|e| e.to_string())?;
    write(&root.join("work.txt"), "before")?;
    write(&root.join("scenario.txt"), scenario)?;
    let config = channel.config(home);
    let connection = match (adapter, entry) {
        ("opencode", _) => "cn_00000000f1f2",
        ("codex-acp", "desktop-auto") => "cn_00000000f1f0",
        _ => "cn_00000000f1f1",
    };
    let catalog = channel.catalog(home).join(connection);
    for folder in [&config, &catalog] {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        let mut parent = Some(folder.as_path());
        while let Some(p) = parent {
            if p == home {
                break;
            }
            chmod(p, 0o700)?;
            parent = p.parent();
        }
    }
    let launch = arr(vec![s(engine), s(entry)]);
    let credentials = if adapter == "opencode" {
        let path = home.join(".local/share/opencode");
        std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
        chmod(&path, 0o700)?;
        path
    } else {
        home.to_path_buf()
    };
    let mut record = obj(vec![
        ("id", s(connection)),
        ("name", s("Fixture engine")),
        ("key_kind", Value::Null),
        ("created_at", s("2026-01-01T00:00:00+00:00")),
        ("updated_at", s("2026-01-01T00:00:00+00:00")),
        ("engine", s(adapter)),
        ("provider", s("fixture")),
        ("endpoint", Value::Null),
        ("launch_command", launch.clone()),
        ("auth_mode", s("native_account")),
        ("qualified", b(true)),
        ("state", s("configured")),
        (
            "credential_ref",
            obj(vec![
                ("kind", s("engine_native_dir")),
                ("path", s(credentials.to_string_lossy())),
                ("owned", b(false)),
            ]),
        ),
        ("max_concurrent_sessions", n(4)),
    ]);
    let approved = obj(vec![
        ("engine", s(adapter)),
        ("provider", s("fixture")),
        ("endpoint", Value::Null),
        ("launch_command", launch),
    ]);
    record.set("approved_fingerprint", s(digest(&approved)));
    write_json(
        &config.join("connections.json"),
        &obj(vec![
            ("schema_version", n(1)),
            ("connections", obj(vec![(connection, record)])),
        ]),
    )?;
    write_json(
        &config.join("defaults.json"),
        &obj(vec![(
            "defaults",
            obj(vec![
                ("route_connection_id", s(connection)),
                ("route_model", s("fixture-model")),
                ("parameters", obj(vec![])),
            ]),
        )]),
    )?;
    write_json(
        &config.join("routing.json"),
        &obj(vec![
            ("model_policy_version", n(2)),
            (
                "enabled",
                obj(vec![(adapter, arr(vec![s("fixture-model")]))]),
            ),
            (
                "models",
                obj(vec![(
                    adapter,
                    obj(vec![
                        ("auto", arr(vec![s("fixture-model")])),
                        (
                            "policy",
                            obj(vec![(
                                "fixture-model",
                                obj(vec![("preferred_for", arr(vec![s("review")]))]),
                            )]),
                        ),
                        (
                            "tiers",
                            obj(vec![(
                                "fixture-model",
                                arr(vec![s("light"), s("standard"), s("deep")]),
                            )]),
                        ),
                    ]),
                )]),
            ),
            (
                "pin",
                obj(vec![("*", s(format!("{adapter}/fixture-model")))]),
            ),
        ]),
    )?;
    let mut route = obj(vec![
        ("engine", s(adapter)),
        ("connection_id", s(connection)),
        ("model", s("fixture-model")),
        ("supported_parameters", arr(vec![])),
    ]);
    let id = format!("xr_{}", &digest(&route)[..24]);
    route.set("id", s(id));
    write_json(
        &catalog.join("cs_fixture.json"),
        &obj(vec![
            ("snapshot_id", s("cs_fixture")),
            (
                "entries",
                arr(vec![obj(vec![
                    ("route", route),
                    ("connection_id", s(connection)),
                    ("catalog_snapshot_id", s("cs_fixture")),
                    (
                        "evidence",
                        obj(vec![(
                            "catalog_obtained",
                            obj(vec![("source", s("discovery"))]),
                        )]),
                    ),
                ])]),
            ),
        ]),
    )?;
    Ok(root)
}

struct FixtureStore {
    home: PathBuf,
    project: PathBuf,
    channel: Channel,
    identity: (u64, u64),
    owner: u32,
    reader: Mutex<Option<Arc<Store>>>,
}

fn fixture_stores() -> &'static Mutex<HashMap<PathBuf, Arc<FixtureStore>>> {
    static STORES: OnceLock<Mutex<HashMap<PathBuf, Arc<FixtureStore>>>> = OnceLock::new();
    STORES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Called only after the checkout and live store have the same validated binding.
pub(super) fn register_fixture_store(
    db: &Path,
    home: &Path,
    project: &Path,
    channel: &Channel,
    core_reader: bool,
) -> Res<()> {
    let mut stores = fixture_stores()
        .lock()
        .map_err(|_| "fixture store registry unavailable")?;
    if !core_reader {
        stores.remove(db);
        return Ok(());
    }
    let metadata = db.symlink_metadata().map_err(|e| e.to_string())?;
    let identity = (metadata.dev(), metadata.ino());
    if stores
        .get(db)
        .is_some_and(|store| store.identity == identity)
    {
        return Ok(());
    }
    stores.insert(
        db.to_owned(),
        Arc::new(FixtureStore {
            home: home.to_owned(),
            project: project.to_owned(),
            channel: channel.clone(),
            identity,
            owner: metadata.uid(),
            reader: Mutex::new(None),
        }),
    );
    Ok(())
}

fn fixture_reader(db: &Path) -> Res<Option<Arc<Store>>> {
    let store = fixture_stores()
        .lock()
        .map_err(|_| "fixture store registry unavailable")?
        .get(db)
        .cloned();
    let Some(store) = store else {
        return Ok(None);
    };
    require(
        store.owner == unsafe { libc::getuid() },
        "format-13+ fixture evidence requires the store owner",
    )?;
    let mut reader = store
        .reader
        .lock()
        .map_err(|_| "fixture store reader unavailable")?;
    if let Some(reader) = reader.as_ref() {
        return Ok(Some(Arc::clone(reader)));
    }
    let key = store.channel.project_key(&store.home, &store.project)?;
    let opened = Store::open(key, OpenMode::LiveReadOnly).map_err(|error| error.to_string())?;
    require(
        opened.key().database() == db,
        "fixture read resolved a different store",
    )?;
    let opened = Arc::new(opened);
    *reader = Some(Arc::clone(&opened));
    Ok(Some(opened))
}

/// Read committed fixture state using the same read-only projection as the service.
/// Keep the existing output shape from SQLite's CLI for archived format-12 fixtures.
pub fn query(db: &Path, sql: &str) -> Res<String> {
    query_inner(db, sql, false)
}

pub(super) fn query_snapshot(db: &Path, sql: &str) -> Res<String> {
    query_inner(db, sql, true)
}

fn query_inner(db: &Path, sql: &str, snapshot: bool) -> Res<String> {
    match fixture_reader(db)? {
        Some(store) => store
            .read(|db| projected_query(db, sql))
            .map_err(|error| error.to_string()),
        None if snapshot => query_disk(db, &format!("BEGIN;\n{sql}\nCOMMIT;")),
        None => query_disk(db, sql),
    }
}

fn projected_query(db: &Connection, sql: &str) -> CoreResult<String> {
    let _select = SelectOnly::new(db)?;
    let mut batch = Batch::new(db, sql);
    let mut output = String::new();
    while let Some(mut statement) = batch.next()? {
        let columns = statement.column_count();
        if !statement.readonly() || columns == 0 {
            return Err(CoreError::Refused("fixture_store_query_requires_select"));
        }
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            for index in 0..columns {
                if index > 0 {
                    output.push('|');
                }
                match row.get_ref(index)? {
                    ValueRef::Null => {}
                    ValueRef::Integer(value) => output.push_str(&value.to_string()),
                    ValueRef::Real(value) => output.push_str(&value.to_string()),
                    ValueRef::Text(value) | ValueRef::Blob(value) => output.push_str(
                        std::str::from_utf8(value)
                            .map_err(|_| CoreError::Refused("fixture_store_query_invalid_utf8"))?,
                    ),
                }
            }
            output.push('\n');
        }
    }
    Ok(output.trim().to_owned())
}

struct SelectOnly<'a> {
    db: &'a Connection,
    _deadline: Box<Instant>,
}

impl<'a> SelectOnly<'a> {
    fn new(db: &'a Connection) -> CoreResult<Self> {
        let deadline = Box::new(Instant::now() + Duration::from_secs(30));
        // The Core read transaction holds the connection mutex. Install the
        // authorizer before SQLite can act on a statement during preparation.
        // Both callbacks are removed before the transaction commits or rolls back.
        unsafe {
            let handle = db.handle();
            if ffi::sqlite3_set_authorizer(handle, Some(select_action), ptr::null_mut())
                != ffi::SQLITE_OK
            {
                return Err(CoreError::Refused("fixture_store_query_guard_unavailable"));
            }
            ffi::sqlite3_progress_handler(
                handle,
                1000,
                Some(query_deadline),
                ptr::from_ref(deadline.as_ref()).cast_mut().cast(),
            );
        }
        Ok(Self {
            db,
            _deadline: deadline,
        })
    }
}

impl Drop for SelectOnly<'_> {
    fn drop(&mut self) {
        // The connection and heap deadline still outlive both registrations.
        unsafe {
            let handle = self.db.handle();
            ffi::sqlite3_progress_handler(handle, 0, None, ptr::null_mut());
            ffi::sqlite3_set_authorizer(handle, None, ptr::null_mut());
        }
    }
}

unsafe extern "C" fn select_action(
    _data: *mut c_void,
    action: c_int,
    table: *const c_char,
    function: *const c_char,
    _schema: *const c_char,
    _view: *const c_char,
) -> c_int {
    // SQLite owns these optional NUL-terminated arguments for this callback.
    let allowed = match action {
        ffi::SQLITE_SELECT | ffi::SQLITE_RECURSIVE => true,
        ffi::SQLITE_READ => {
            !table.is_null()
                && !unsafe { CStr::from_ptr(table) }
                    .to_bytes()
                    .starts_with(b"pragma_")
        }
        ffi::SQLITE_FUNCTION => {
            if function.is_null() {
                return ffi::SQLITE_DENY;
            }
            let name = unsafe { CStr::from_ptr(function) }.to_bytes();
            // SQLite's read-only flags do not cover a function's own file I/O.
            !name.eq_ignore_ascii_case(b"load_extension")
                && !name.eq_ignore_ascii_case(b"cortex_history_mutate")
        }
        _ => false,
    };
    if allowed {
        ffi::SQLITE_OK
    } else {
        ffi::SQLITE_DENY
    }
}

unsafe extern "C" fn query_deadline(data: *mut c_void) -> c_int {
    // SelectOnly owns this deadline until the callback is unregistered.
    c_int::from(Instant::now() >= *unsafe { &*data.cast::<Instant>() })
}

pub(crate) fn read_history(
    database: &Path,
    session: &str,
    seq: i64,
    kind: &str,
    raw: String,
) -> Res<String> {
    if !journal::is_reference(kind, &raw) {
        return Ok(raw);
    }
    let resolve = |db: &Connection| journal::resolve(db, session, seq, kind, raw);
    let result = if let Some(store) = fixture_reader(database)? {
        store.read(resolve)
    } else {
        let db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| error.to_string())?;
        resolve(&db)
    };
    result.map_err(|error| error.to_string())
}

/// Read the physical selector and archived SQLite fixtures.
pub(super) fn query_disk(db: &Path, sql: &str) -> Res<String> {
    let done = capture(
        std::process::Command::new("sqlite3")
            .args(["-readonly", "-batch", "-noheader", "-cmd", ".timeout 5000"])
            .arg(db)
            .arg(sql),
        Duration::from_secs(30),
    )?;
    require(
        done.code == 0,
        &format!("store query failed: {}", tail(&done.stderr)),
    )?;
    Ok(done.stdout.trim().to_string())
}

pub fn count(db: &Path, sql: &str) -> Res<i64> {
    query(db, sql)?
        .parse::<i64>()
        .map_err(|_| "store query returned no count".to_string())
}

pub fn state(home: &Path, root: &Path, channel: &Channel) -> Res<Option<String>> {
    match channel.store_anchor(root).symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    let db = channel.store_db(home, root)?;
    let out = query(
        &db,
        "SELECT state FROM runtime_tasks ORDER BY rowid DESC LIMIT 1",
    )?;
    Ok((!out.is_empty()).then_some(out))
}

pub fn evidence(
    home: &Path,
    root: &Path,
    channel: &Channel,
    paused: bool,
) -> Res<Vec<(&'static str, Value)>> {
    let db = channel.store_db(home, root)?;
    let row = query(
        &db,
        "SELECT task_id||'|'||state FROM runtime_tasks ORDER BY rowid DESC LIMIT 1",
    )?;
    let (task, status) = row.split_once('|').ok_or("no native task row")?;
    require(status == "COMPLETED", "native task not completed")?;
    let q = |sql: String| count(&db, &sql);
    require(
        q(format!("SELECT count(*) FROM runtime_events WHERE task_id='{task}' AND type='TASK_CREATED' AND json_extract(payload_json,'$.execution_host')='rust'"))? == 1,
        "native task was not created by the Rust execution host exactly once",
    )?;
    require(q(format!("SELECT count(*) FROM delegation_provisioning WHERE task_id='{task}' AND status!='terminated'"))? == 0, "provisioning not terminated")?;
    require(q(format!("SELECT count(*) FROM capacity_reservations WHERE task_id='{task}' AND state!='released'"))? == 0, "capacity not released")?;
    require(q(format!("SELECT count(*) FROM runtime_events WHERE task_id='{task}' AND type='NATIVE_RECOVERY_REQUIRED'"))? == 0, "native recovery required")?;
    let checks = q(format!("SELECT count(*) FROM runtime_requests WHERE task_id='{task}' AND operation='native_command_output'"))?;
    require(checks > 0, "no contained verification")?;
    if paused {
        for event in ["OWNER_TASK_PAUSED", "OWNER_TASK_RESUMED"] {
            require(
                q(format!(
                    "SELECT count(*) FROM runtime_events WHERE task_id='{task}' AND type='{event}'"
                ))? == 1,
                "missing or duplicate pause/resume event",
            )?;
        }
    }
    Ok(vec![
        ("task_id", s(task)),
        ("state", s(status)),
        ("contained_checks", n(checks)),
        ("paused_resumed", b(paused)),
    ])
}

fn creation_project_picker(nodes: &[Node]) -> Option<Node> {
    let areas: Vec<_> = nodes
        .iter()
        .filter(|n| n.name == "What to create and where" && n.w > 0 && n.h > 0)
        .collect();
    let [area] = areas.as_slice() else {
        return None;
    };
    // The form's first picker follows its Task/Sprint buttons. A sidebar project
    // link or a retained page cannot stand in for the selected creation project.
    nodes
        .iter()
        .find(|n| {
            matches!(n.role.as_str(), "button" | "push button")
                && n.enabled
                && n.name != "Task"
                && n.name != "Sprint"
                && n.w > 0
                && n.h > 0
                && n.x >= area.x
                && n.y >= area.y
                && n.x + n.w <= area.x + area.w
                && n.y + n.h <= area.y + area.h
        })
        .cloned()
}

fn creation_targets_project(nodes: &[Node], project: &str) -> bool {
    creation_project_picker(nodes)
        .is_some_and(|n| n.name.split_whitespace().last() == Some(project))
}

fn native_result_rendered(nodes: &[Node], title: &str, synthesis: &str) -> bool {
    let active_tab = nodes
        .iter()
        .any(|node| node.role == "page tab" && node.name == title && node.selected);
    let pane = nodes
        .iter()
        .find(|node| node.role == "scroll pane" && node.name == title && node.w > 0 && node.h > 0);
    active_tab
        && pane.is_some_and(|pane| {
            let contains = |node: &Node| {
                node.w > 0
                    && node.h > 0
                    && node.x >= pane.x
                    && node.y >= pane.y
                    && node.x + node.w <= pane.x + pane.w
                    && node.y + node.h <= pane.y + pane.h
            };
            nodes
                .iter()
                .any(|node| node.role == "heading" && node.name == "Result v1" && contains(node))
                && nodes.iter().any(|node| {
                    node.role == "paragraph" && node.text == synthesis && contains(node)
                })
        })
}

pub fn journey(input: &Input, backend: &str, channel: &Channel) -> Res<()> {
    let home = Path::new("/home/acceptance");
    let root = home.join("native-journey");
    input.click("Add project", &[], false)?;
    wait("native project picker", || {
        Ok(input
            .find("Search for folder", &["list item"], true)?
            .is_some())
    })?;
    input.click("Search for folder", &["list item"], true)?;
    input.fill("Search for folder", &root.to_string_lossy())?;
    wait("native project resolved", || {
        Ok(input
            .find("native-journey", &["list item"], true)?
            .is_some())
    })?;
    // The result list can re-render between locating the row and the pointer press; a press
    // that landed on a replaced row leaves the picker open, so press the live row again.
    let mut attempt = 0;
    loop {
        attempt += 1;
        input.click("native-journey", &["list item"], true)?;
        match wait_secs("native activation", 15, || input.has("Activate", &[])) {
            Ok(()) => break,
            Err(e)
                if attempt < 3
                    && input
                        .find("native-journey", &["list item"], true)?
                        .is_some() =>
            {
                eprintln!("{{\"step\": \"native_picker_press_retry\", \"attempt\": {attempt}, \"after\": {:?}}}", e);
            }
            Err(e) => return Err(e),
        }
    }
    input.click("Activate", &[], false)?;
    wait_secs("native project ready", 60, || {
        Ok(!input.has("Activate", &[])? && input.has("New task", &[])?)
    })?;
    for paused in [false, true] {
        let title = if paused {
            "Native resumable journey"
        } else {
            "Native completed journey"
        };
        write(&root.join("scenario.txt"), if paused { "hold" } else { "" })?;
        input.click("New task", &[], false)?;
        wait("native task editor", || input.has("Describe the task", &[]))?;
        // Activation and navigation publish independently. Select the intended
        // project explicitly instead of inheriting whichever page is still open.
        let picker = wait_with("native creation project picker", 30, || {
            Ok(creation_project_picker(&input.nodes()?))
        })?;
        input.click_at(
            (picker.x + picker.w / 2) as f64,
            (picker.y + picker.h / 2) as f64,
        )?;
        wait("native project creation choice", || {
            input.has("native-journey", &["menu item"])
        })?;
        input.click("native-journey", &["menu item"], false)?;
        wait("native creation project selected", || {
            Ok(creation_targets_project(&input.nodes()?, "native-journey"))
        })?;
        input.fill("Describe the task", title)?;
        wait("native task defaults to the current project branch", || {
            Ok(input.has("Working branch", &["combo box"])?
                && input.nodes()?.iter().any(|node| {
                    node.role == "menu item"
                        && node.name == "main (project folder)"
                        && node.selected
                }))
        })?;
        input.click("Save draft", &[], false)?;
        wait("native draft saved", || {
            Ok(!input.has("Save draft", &[])? && input.find(title, &["link"], true)?.is_some())
        })?;
        let db = channel.store_db(home, &root)?;
        let title_sql = title.replace('\'', "''");
        require(count(&db, &format!("SELECT count(*) FROM workspace_tasks WHERE description='{title_sql}' AND execution_id IS NULL"))? == 1,
            "native draft is not uniquely bound to the selected fixture project before Start")?;
        let bound = query(&db, &format!("SELECT task_id||'|'||project_id FROM workspace_tasks WHERE description='{title_sql}' AND execution_id IS NULL"))?;
        let (draft, project) = bound
            .split_once('|')
            .ok_or("native draft binding unavailable")?;
        input.click(title, &["link"], true)?;
        wait("native task conversation", || {
            Ok(input.find_in(TASK_COMPOSER, "Start")?.is_some())
        })?;
        // Start, Stop and Resume are the task composer's one action button; the title band has none of them.
        input.click_in(TASK_COMPOSER, "Start")?;
        let runtime = wait_with("native started draft execution binding", 30, || {
            let task = query(&db, &format!("SELECT e.runtime_task_id FROM workspace_tasks w JOIN workspace_executions e USING(execution_id) WHERE w.task_id='{draft}'"))?;
            Ok((!task.is_empty()).then_some(task))
        })?;
        let task_state = || {
            query(
                &db,
                &format!("SELECT state FROM runtime_tasks WHERE task_id='{runtime}'"),
            )
        };
        if paused {
            wait_secs("native worker live", 60, || {
                if task_state()? != "EXECUTING" {
                    return Ok(false);
                }
                Ok(count(&channel.store_db(home, &root)?, GENERAL_WORKER_READY_QUERY)? == 1)
            })?;
            // The composer is empty here, so its action button is Stop.
            wait("native stop button", || input.has_in(TASK_COMPOSER, "Stop"))?;
            input.click_in(TASK_COMPOSER, "Stop")?;
            wait("native task paused", || {
                // Exact controls, not text: the opposite button must be shown and this one gone.
                Ok(input.has_in(TASK_COMPOSER, "Resume")?
                    && !input.any_button("Stop")?
                    && task_state()? == "PAUSED")
            })?;
            write(&root.join("scenario.txt"), "")?;
            input.click_in(TASK_COMPOSER, "Resume")?;
        }
        wait_secs("native task completed", 90, || {
            Ok(task_state()? == "COMPLETED")
        })?;
        // The native fixture uses the default English coordinator synthesis,
        // distinct from the worker's summary rendered in the worker panel.
        let synthesis = query(
            &db,
            &format!("SELECT synthesis FROM runtime_tasks WHERE task_id='{runtime}'"),
        )?;
        require(
            synthesis == "The requested change is complete.",
            "unexpected coordinator synthesis for the native draft execution",
        )?;
        wait_secs("native result rendered", 30, || {
            Ok(native_result_rendered(&input.nodes()?, title, &synthesis))
        })?;
        require(
            !input.seen("Stale result")?,
            "unchanged native result was labelled stale",
        )?;
        let observed = evidence(home, &root, channel, paused)?;
        require(
            observed
                .iter()
                .find(|(k, _)| *k == "task_id")
                .and_then(|(_, v)| v.as_str())
                == Some(runtime.as_str()),
            "native completion evidence belongs to another draft execution",
        )?;
        let mut pairs = vec![
            ("backend", s(backend)),
            ("draft_id", s(draft)),
            ("project_id", s(project)),
        ];
        pairs.extend(observed);
        emit("native_task_journey", pairs);
        input.click("native-journey", &["link"], false)?;
        wait("native return to project board", || {
            Ok(input
                .find("New task", &["button", "push button"], false)?
                .is_some())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod project_binding_tests {
    use super::*;
    use cortex_core::store::executor::StoreExecutor;

    #[test]
    fn fixture_queries_reopen_committed_format_13_state_read_only() {
        let home = crate::proc::TempDir::new("installed-format13").unwrap();
        let home_path = home.0.canonicalize().unwrap();
        let project = home_path.join("fixture");
        std::fs::create_dir(&project).unwrap();
        let channel = Channel::new("dev").unwrap();
        let key = channel.project_key(&home_path, &project).unwrap();
        let writer = StoreExecutor::open_workspace(key).unwrap();
        let db = channel
            .store_destination(&home_path, &project)
            .join("cortex.sqlite3");
        register_fixture_store(&db, &home_path, &project, &channel, true).unwrap();
        assert_eq!(query(&db, "SELECT count(*) FROM tasks").unwrap(), "0");
        assert_eq!(
            query(
                &db,
                "SELECT count(*) FROM host_transcript; SELECT count(*) FROM host_updates",
            )
            .unwrap(),
            "0\n0"
        );

        let project_name = project.to_str().unwrap().to_owned();
        writer
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO tasks VALUES ('fixture-task',?,'now')",
                    [&project_name],
                )?;
                tx.execute(
                    "INSERT INTO acp_host_sessions VALUES ('fixture-session',?,'fixture-task','{}','{}','[]','now',NULL)",
                    [&project_name],
                )?;
                let raw = journal::store_body(tx, "fixture-session", 0, "text", "retained answer")?;
                tx.execute(
                    "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                     VALUES ('fixture-session',0,'agent_message',?,'now')",
                    [&raw],
                )?;
                let raw = journal::store_body(
                    tx,
                    "fixture-session",
                    0,
                    "update",
                    r#"{"sessionUpdate":"usage_update","fixture":"retained update"}"#,
                )?;
                tx.execute(
                    "INSERT INTO host_updates(session_id,seq,update_json,created_at)
                     VALUES ('fixture-session',0,?,'now')",
                    [&raw],
                )?;
                Ok(())
            })
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap();
        let raw = query(&db, "SELECT text FROM host_transcript").unwrap();
        assert_eq!(
            read_history(&db, "fixture-session", 0, "text", raw).unwrap(),
            "retained answer"
        );
        let raw = query(&db, "SELECT update_json FROM host_updates").unwrap();
        assert_eq!(
            read_history(&db, "fixture-session", 0, "update", raw).unwrap(),
            r#"{"sessionUpdate":"usage_update","fixture":"retained update"}"#
        );
        assert!(query(&db, "SELECT * FROM tasks; DELETE FROM tasks").is_err());
        assert!(query(&db, "PRAGMA query_only=OFF").is_err());
        assert!(query(&db, "ATTACH DATABASE 'unexpected.sqlite3' AS external").is_err());
        assert!(query(
            &db,
            "SELECT Cortex_History_Mutate(
                    'host_updates', 0, 'INSERT', NULL, 1, 'fixture-session', 7, '{}', 'now'
                )",
        )
        .is_err());
        assert_eq!(
            query(
                &db,
                "SELECT id FROM tasks; SELECT kind,seq FROM host_transcript",
            )
            .unwrap(),
            "fixture-task\nagent_message|0"
        );
        register_fixture_store(&db, &home_path, &project, &channel, false).unwrap();
    }

    fn node(role: &str, name: &str, x: i64, y: i64, w: i64, h: i64) -> Node {
        Node {
            role: role.into(),
            name: name.into(),
            text: String::new(),
            x,
            y,
            w,
            h,
            enabled: true,
            focused: false,
            selected: false,
        }
    }

    #[test]
    fn a_sidebar_target_and_old_project_controls_do_not_bind_a_new_draft() {
        let mut nodes = vec![
            node("link", "N native-journey", 0, 100, 180, 30),
            node("panel", "What to create and where", 250, 100, 700, 60),
            node("button", "Task", 255, 110, 50, 30),
            node("button", "Sprint", 310, 110, 50, 30),
            node("button", "J journey", 370, 110, 180, 30),
            node("button", "Settings profile", 560, 110, 180, 30),
        ];
        assert!(!creation_targets_project(&nodes, "native-journey"));
        nodes[4].name = "N native-journey".into();
        assert!(creation_targets_project(&nodes, "native-journey"));
        nodes[4].name.push('2');
        assert!(!creation_targets_project(&nodes, "native-journey"));
        nodes[4].name = "N native-journey".into();
        nodes[4].h = 0;
        assert!(!creation_targets_project(&nodes, "native-journey"));
        nodes[4].h = 30;
        nodes.push(nodes[1].clone());
        assert!(creation_project_picker(&nodes).is_none());
    }
}
