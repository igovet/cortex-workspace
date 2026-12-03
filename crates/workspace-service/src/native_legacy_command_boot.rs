//! Process settlement for an old outside command whose own process record is absent.
use cortex_core::CoreResult;
use rusqlite::Connection;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

/// A native command channel is backed by one live bridge holding a fresh
/// credential. Only its digest survives in the store, and a replacement
/// bridge always gets a different channel. A process observation from that
/// exact bridge can therefore identify its boot even when an individual
/// command did not leave its own process identity.
pub(super) fn previous_bridge_boot(
    db: &Connection,
    task: &str,
    actor: &str,
    key: &str,
    reference: &str,
    current: &str,
) -> CoreResult<Option<String>> {
    let boots = db.prepare(
        "WITH lost AS (
           SELECT s.id,json_extract(s.payload_json,'$.channel_id') AS channel,
                  json_extract(s.payload_json,'$.argv') AS argv
           FROM runtime_events s
           WHERE s.task_id=?1 AND s.type='NATIVE_COMMAND_STARTED'
             AND json_extract(s.payload_json,'$.ref')=?4
         )
         SELECT DISTINCT json_extract(p.payload_json,'$.process_identity.boot_id')
         FROM trusted_channels c JOIN delegation_provisioning d
           ON d.task_id=c.task_id AND d.channel_id=c.channel_id AND d.attempt_id=c.attempt_id
           AND d.owner_epoch=c.owner_epoch
         JOIN runtime_events s ON s.task_id=c.task_id AND s.type='NATIVE_COMMAND_STARTED'
           AND json_extract(s.payload_json,'$.channel_id')=c.channel_id
         JOIN runtime_events p ON p.task_id=s.task_id AND p.type='NATIVE_COMMAND_PROCESS'
           AND p.id>s.id AND json_extract(p.payload_json,'$.ref')=json_extract(s.payload_json,'$.ref')
         WHERE c.task_id=?1 AND c.channel_id=?2 AND c.revoked_at IS NOT NULL AND d.status='terminated'
           AND json_extract(s.payload_json,'$.ref')<>?4
           AND (SELECT count(*) FROM lost)=1
           AND EXISTS (
             SELECT 1 FROM runtime_events r, lost WHERE lost.channel=?2 AND r.task_id=?1 AND r.id>lost.id
               AND r.type='NATIVE_COMMAND_RECOVERED' AND json_extract(r.payload_json,'$.request_key')=?3
               AND json_extract(r.payload_json,'$.channel_id')=?2 AND json_extract(r.payload_json,'$.ref')=?4
               AND json_extract(r.payload_json,'$.handle_state')='unknown'
               AND json_extract(r.payload_json,'$.outcome')='unknown'
               AND json_type(r.payload_json,'$.replayed')='false'
               AND json_extract(r.payload_json,'$.leader_observation')='identity_unavailable'
               AND json_type(r.payload_json,'$.process_identity')='null'
               AND EXISTS (SELECT 1 FROM runtime_requests q WHERE q.task_id=?1 AND q.actor=?2 AND q.request_key=?3
                 AND q.operation='outside_command' AND json_extract(q.result_json,'$.tool_call_ref')=?4
                 AND json_type(q.result_json,'$.wait_supported')='false'
                 AND json_type(q.result_json,'$.argv')='array'
                 AND json_extract(q.result_json,'$.argv')=lost.argv)
           )
         LIMIT 2",
    )?.query_map((task, actor, key, reference), |r| r.get::<_, Option<String>>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let [Some(previous)] = boots.as_slice() else {
        return Ok(None);
    };
    let current = normalized_id(current);
    let previous = normalized_id(previous);
    Ok(previous.filter(|previous| current.as_ref().is_some_and(|current| previous != current)))
}

fn normalized_id(id: &str) -> Option<String> {
    let id = id.trim();
    let plain = if id.len() == 36
        && [8, 13, 18, 23]
            .into_iter()
            .all(|i| id.as_bytes()[i] == b'-')
    {
        id.replace('-', "")
    } else {
        id.to_owned()
    };
    (plain.len() == 32
        && plain.bytes().all(|c| c.is_ascii_hexdigit())
        && plain.bytes().any(|c| c != b'0'))
    .then(|| plain.to_ascii_lowercase())
}

fn journal_matches(record: &Value, boot: &str, machine: &str) -> bool {
    record["_BOOT_ID"].as_str() == Some(boot) && record["_MACHINE_ID"].as_str() == Some(machine)
}

/// The boot ID must also belong to this machine. Query one trusted journal
/// record at most once per candidate boot in this service process. A missing
/// journal, command or permission does not establish a local boot.
pub(super) fn known_local_boot(boot: &str) -> bool {
    static OBSERVED: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let Ok(mut observed) = OBSERVED.get_or_init(|| Mutex::new(HashMap::new())).lock() else {
        return false;
    };
    *observed.entry(boot.to_owned()).or_insert_with(|| {
        let Some(machine) = std::fs::read_to_string("/etc/machine-id")
            .ok()
            .and_then(|id| normalized_id(&id))
        else {
            return false;
        };
        let output = std::process::Command::new("/usr/bin/timeout")
            .args([
                "--kill-after=1",
                "3",
                "/usr/bin/journalctl",
                "--boot",
                boot,
                "--lines=1",
                "--output=json",
                "--output-fields=_BOOT_ID,_MACHINE_ID",
                "--no-pager",
                "--quiet",
                &format!("_MACHINE_ID={machine}"),
            ])
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let Ok(output) = output else {
            return false;
        };
        output.status.success()
            && output.stdout.len() <= 4096
            && serde_json::from_slice::<Value>(&output.stdout)
                .is_ok_and(|record| journal_matches(&record, boot, &machine))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn local_journal_requires_exact_boot_and_machine() {
        let proof = json!({"_BOOT_ID":"old","_MACHINE_ID":"ours"});
        assert!(journal_matches(&proof, "old", "ours"));
        assert!(!journal_matches(&proof, "new", "ours"));
        assert!(!journal_matches(&proof, "old", "foreign"));
        assert!(!journal_matches(&Value::Null, "old", "ours"));
    }
}
