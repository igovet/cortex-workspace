//! No-paid native journey fixtures; only disposable installed systemd containers.

use super::channel::Channel;
use super::input::{Input, Node, TASK_COMPOSER};
use super::util::*;
use crate::json::{dumps, Format, Res, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// One read-only query against a project's store; rows are `|`-separated.
pub fn query(db: &Path, sql: &str) -> Res<String> {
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
        wait_secs("native result rendered", 30, || {
            input.seen("Fixture result.")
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
