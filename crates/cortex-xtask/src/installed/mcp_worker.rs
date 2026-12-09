//! No-paid worker lifecycle through the installed service's public socket.

use super::{channel::Channel, native, seed_large::rpc, util::*};
use crate::json::{Res, Value};
use std::path::Path;

const CALLS: &str = r#"
SELECT c.channel_id,c.assignment_id
FROM trusted_channels c
JOIN workspace_executions x ON x.runtime_task_id=c.task_id
JOIN delegation_provisioning d ON d.channel_id=c.channel_id AND d.task_id=c.task_id
JOIN runtime_events e ON e.task_id=c.task_id AND e.type='NATIVE_EXTERNAL_MCP_OFFERED'
 AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
JOIN runtime_events a ON a.task_id=c.task_id AND a.type='EXTERNAL_TOOL_AUTHORIZED'
 AND json_extract(a.payload_json,'$.channel_id')=c.channel_id
JOIN runtime_requests r ON r.task_id=c.task_id AND r.actor=c.channel_id
WHERE d.role_id='worker-general' AND length(d.engine_session_ref)>0
 AND EXISTS (SELECT 1 FROM json_each(e.payload_json,'$.servers')
             WHERE json_extract(value,'$.server')='codebase-memory-mcp'
               AND json_extract(value,'$.tools')>0)
 AND json_extract(a.payload_json,'$.server')='codebase-memory-mcp'
 AND json_extract(a.payload_json,'$.tool')='list_projects'
 AND json_extract(a.payload_json,'$.request_id')=3
 AND r.operation='external_call' AND r.request_key='external:["codebase-memory-mcp",3]'
 AND json_extract(r.result_json,'$.complete')=1
 AND json_extract(r.result_json,'$.receipt.id')=3
 AND json_extract(r.result_json,'$.receipt.result.isError')=0
 AND json_extract(r.result_json,'$.receipt.result.structuredContent.total')=0
ORDER BY e.id
"#;

pub(super) fn exercise(channel: &Channel, root: &Path, adapter: &str, phase: &str) -> Res<()> {
    super::require_container(true)?;
    let home = Path::new("/home/acceptance");
    require(
        root.parent() == Some(home) && root.is_dir(),
        "invalid fixture checkout",
    )?;
    require(
        matches!(adapter, "codex-acp" | "opencode"),
        "invalid fixture adapter",
    )?;
    let invoke = |method, params| rpc(&channel.socket, method, params);
    let registration = invoke(
        "projects.register",
        obj(vec![
            ("root", s(root.to_string_lossy())),
            ("displayName", s(adapter)),
        ]),
    )?;
    let project = registration
        .get("projectId")
        .and_then(Value::as_str)
        .ok_or("no installed MCP project identity")?;
    let project_key = || obj(vec![("projectId", s(project))]);
    // Registration persists the activation intent. The installed service opens
    // that project during restart, possibly before its status is ready.
    if phase == "start" {
        invoke("projects.activate", project_key())?;
    }
    wait_secs("installed MCP project ready", 60, || {
        Ok(invoke("projects.status", project_key())?
            .get("ready")
            .is_some_and(Value::truthy))
    })?;
    let db = channel.store_db(home, root)?;
    let action = |name| -> Res<()> {
        let row = native::query(&db,
            "SELECT e.execution_id,t.version FROM workspace_executions e JOIN workspace_tasks t USING(task_id)")?;
        let (execution, version) = row.split_once('|').ok_or("no execution identity/version")?;
        require(
            !execution.is_empty() && version.parse::<u64>().is_ok(),
            "ambiguous execution",
        )?;
        invoke(
            "executions.control",
            obj(vec![
                ("projectId", s(project)),
                ("executionId", s(execution)),
                ("expectedVersion", s(version)),
                ("requestId", s(format!("installed-cbm-{name}"))),
                ("action", s(name)),
            ]),
        )?;
        Ok(())
    };
    match phase {
        "start" => {
            let request = |op, target, version, payload| -> Res<String> {
                let result = invoke(
                    "workspace",
                    obj(vec![
                        ("protocol", obj(vec![("major", n(1)), ("minor", n(8))])),
                        ("requestId", s(format!("installed-cbm-{op}"))),
                        ("projectId", s(project)),
                        ("actorId", s("uid:1001")),
                        ("operation", s(op)),
                        ("target", s(target)),
                        ("expectedVersion", s(version)),
                        ("ownerEpoch", Value::Null),
                        ("payload", payload),
                    ]),
                )?;
                let receipt = result.get("receipt").unwrap_or(&result);
                require(
                    receipt.get("outcome").and_then(Value::as_str) == Some("recorded"),
                    "installed MCP workspace request refused",
                )?;
                receipt
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| "no installed MCP workspace receipt target".into())
            };
            let draft = request(
                "tasks.create",
                project,
                "0",
                obj(vec![
                    ("description", s("Check the installed codebase-memory tool")),
                    ("checkout", obj(vec![("kind", s("main"))])),
                ]),
            )?;
            request("tasks.start", &draft, "1", obj(vec![]))?;
            wait_secs("fresh installed CBM worker receipt", 45, || {
                Ok(native::query(&db, CALLS)?.lines().count() == 1)
            })?;
            action("pause")?;
            wait_secs("installed CBM worker paused", 30, || {
                Ok(native::state(home, root, channel)?.as_deref() == Some("PAUSED"))
            })?;
            write(
                &root.join("scenario.txt"),
                &format!("installed-cbm-{adapter}"),
            )?;
        }
        "resume" => {
            require(
                native::state(home, root, channel)?.as_deref() == Some("PAUSED"),
                "installed MCP task did not survive service restart as paused",
            )?;
            require(
                native::query(&db, CALLS)?.lines().count() == 1,
                "fresh call receipt missing after restart",
            )?;
            action("resume")?;
            wait_secs("resumed installed CBM worker receipt", 60, || {
                Ok(native::query(&db, CALLS)?.lines().count() == 2)
            })?;
            wait_secs("installed CBM task completion", 90, || {
                Ok(native::state(home, root, channel)?.as_deref() == Some("COMPLETED"))
            })?;
            let mut rows = native::evidence(home, root, channel, true)?;
            let calls = native::query(&db, CALLS)?;
            let identities = calls
                .lines()
                .map(|line| {
                    line.split_once('|')
                        .ok_or("incomplete installed CBM call identity")
                })
                .collect::<Result<Vec<_>, _>>()?;
            require(
                identities.len() == 2
                    && identities
                        .iter()
                        .all(|(c, a)| !c.is_empty() && !a.is_empty())
                    && identities[0].0 != identities[1].0
                    && identities[0].1 != identities[1].1,
                "installed CBM receipts must bind to two independent worker attempts",
            )?;
            rows.extend([
                ("adapter", s(adapter)),
                (
                    "transport",
                    s(if adapter == "codex-acp" {
                        "launcher"
                    } else {
                        "acp"
                    }),
                ),
                (
                    "channels",
                    arr(identities.iter().map(|(channel, _)| s(*channel)).collect()),
                ),
                (
                    "assignments",
                    arr(identities
                        .iter()
                        .map(|(_, assignment)| s(*assignment))
                        .collect()),
                ),
            ]);
            emit("installed_bundled_mcp_worker_restart", rows);
        }
        _ => return Err("invalid installed MCP phase".into()),
    }
    Ok(())
}
