//! `command_run` / `command_status`: argv commands (no shell) inside the project, receipts under `commands/`.
use super::*;
use crate::exec::run_argv;
use crate::util::tail;
use std::time::Duration;

const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 1800;
const TAIL: usize = 64 * 1024;

pub(crate) fn effective_timeout(requested: Option<u64>) -> u64 {
    requested.unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT)
}

fn safe_ref(r: &str) -> bool {
    !r.is_empty() && r.len() <= 128 && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn render(rec: &Value) -> String {
    format!(
        "status: {} exit_code: {}\nstdout:\n{}\nstderr:\n{}",
        rec["status"].as_str().unwrap_or(""),
        rec["exit_code"],
        rec["stdout"].as_str().unwrap_or(""),
        rec["stderr"].as_str().unwrap_or("")
    )
}

impl<S: Ports> CortexTools<S> {
    pub(super) fn command_run(&self, ch: &Channel, a: &Value) -> R {
        let argv = string_list(a, "argv")?;
        if argv.is_empty() || argv.len() > 128 {
            return Err(ToolError::Invalid("argv needs 1 to 128 items".into()));
        }
        let cwd = self.paths.resolve(str_arg(a, "cwd").unwrap_or("."), Access::Read).map_err(path_err)?;
        if !cwd.abs.is_dir() {
            return Err(refused("not_a_directory", format!("cwd {} is not a directory", cwd.rel)));
        }
        let node = self.node_of(ch)?;
        let sandbox = sandbox::decide(ch.profile(), ch.stage(), node.plan().is_read_only());
        let run_argv_final = match sandbox {
            sandbox::Sandbox::None => argv.clone(),
            sandbox::Sandbox::ReadOnly => {
                let bwrap = sandbox::find_bwrap().ok_or_else(|| {
                    refused("sandbox_unavailable", "read-only roles run commands under bubblewrap, which is not installed (install `bubblewrap`); refusing to run unsandboxed")
                })?;
                sandbox::bwrap_argv(&bwrap.to_string_lossy(), self.paths.root(), &cwd.abs, &argv)
            }
        };
        let timeout = effective_timeout(u64_arg(a, "timeout_seconds"));
        let started = Utc::now();
        let out = run_argv(&run_argv_final, &cwd.abs, Duration::from_secs(timeout), &[], TAIL).map_err(|e| match e {
            crate::exec::RunError::Spawn(m) => refused("spawn_failed", m),
        })?;
        let reference = format!("cmd_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let rec = json!({
            "tool_call_ref": reference, "channel": self.cfg.channel.as_str(), "argv": argv, "sandbox": format!("{sandbox:?}"), "cwd": cwd.rel,
            "status": if out.timed_out { "timed_out" } else { "completed" }, "exit_code": out.exit_code,
            "timed_out": out.timed_out, "timeout_seconds": timeout,
            "stdout": tail(&out.stdout_tail, TAIL), "stderr": tail(&out.stderr_tail, TAIL),
            "stdout_bytes": out.stdout_bytes, "stderr_bytes": out.stderr_bytes,
            "output_truncated": out.stdout_bytes as usize > TAIL || out.stderr_bytes as usize > TAIL,
            "duration_ms": out.duration_ms as u64, "started_at": started, "finished_at": Utc::now(),
        });
        std::fs::create_dir_all(&self.cfg.commands_dir).map_err(|e| io_err("commands dir", e))?;
        let path = self.cfg.commands_dir.join(format!("{reference}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(&rec).unwrap_or_default()).map_err(|e| io_err("command receipt", e))?;
        Ok(ToolOutput::text(render(&rec)).with_structured(rec))
    }

    pub(super) fn command_status(&self, ch: &Channel, a: &Value) -> R {
        let _ = ch;
        let r = req_str(a, "tool_call_ref")?;
        let missing = || refused("not_found", format!("no command {r} on this channel"));
        if !safe_ref(r) {
            return Err(missing());
        }
        let bytes = std::fs::read(self.cfg.commands_dir.join(format!("{r}.json"))).map_err(|_| missing())?;
        let rec: Value = serde_json::from_slice(&bytes).map_err(|e| ToolError::Internal(e.to_string()))?;
        if rec["channel"].as_str() != Some(self.cfg.channel.as_str()) {
            return Err(missing());
        }
        Ok(ToolOutput::text(render(&rec)).with_structured(rec))
    }
}
