//! Tool use cases. `CortexTools` is generic over the domain ports so unit tests run on the in-memory fakes.
//! It owns no business rules: it parses arguments, calls aggregate methods, persists through ports,
//! and maps domain errors to MCP refusals.
use crate::paths::{Access, PathRefusal, ProjectPaths};
use cortex_domain::*;
use cortex_mcp::{ToolDef, ToolError, ToolHandler, ToolOutput};
use cortex_store::Resources;
use chrono::Utc;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

mod command;
mod coordinator;
mod project;
mod questions;
mod reports;
mod sandbox;
mod worker;
mod write;

#[cfg(test)]
pub(crate) use command::effective_timeout;

#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;

/// All the ports the tools need (the file store and the in-memory fake both qualify).
pub trait Ports:
    ProjectRepo + TaskRepo + NodeRepo + EventLog + ReportStore + QuestionRepo + ChannelRepo + RequestReceipts + Send + Sync
{
}
impl<T> Ports for T where
    T: ProjectRepo + TaskRepo + NodeRepo + EventLog + ReportStore + QuestionRepo + ChannelRepo + RequestReceipts + Send + Sync
{
}

pub(crate) type R = Result<ToolOutput, ToolError>;

/// Per-process channel configuration.
#[derive(Clone)]
pub struct ToolConfig {
    pub task: TaskRef,
    pub channel: ChannelId,
    pub secret: String,
    pub project_root: PathBuf,
    /// `<task dir>/commands`
    pub commands_dir: PathBuf,
    pub resources: Resources,
    /// Tools offered on this channel (for `tools_discover`).
    pub offered: Vec<ToolDef>,
}

const COORDINATOR_ONLY: &[&str] = &["plan_submit", "answer_submit", "synthesis_submit", "verification_submit", "user_question_request"];
const WORKER_ONLY: &[&str] = &[
    "result_submit", "ask_question", "project_write", "project_edit", "project_delete", "project_mkdir", "command_run", "command_status",
];
const SHARED: &[&str] = &[
    "replan_request", "scope_request", "escalation_request", "task_get_context", "list_reports", "read_report", "create_draft",
    "read_draft", "draft_write", "write_report", "read_skill", "tools_discover", "project_read", "project_search", "project_glob",
    "project_git", "read_batch",
];
/// Read-only tools `read_batch` may run.
const BATCHABLE: &[&str] =
    &["command_status", "list_reports", "project_git", "project_read", "read_draft", "read_report", "read_skill", "tools_discover"];

/// Whether a tool name is implemented by this crate (role gating happens per call).
pub fn is_implemented_tool(name: &str) -> bool {
    COORDINATOR_ONLY.contains(&name) || WORKER_ONLY.contains(&name) || SHARED.contains(&name)
}

fn role_allows(role: ChannelRole, name: &str) -> bool {
    match role {
        ChannelRole::Coordinator => COORDINATOR_ONLY.contains(&name) || SHARED.contains(&name),
        ChannelRole::Worker => WORKER_ONLY.contains(&name) || SHARED.contains(&name),
    }
}

pub struct CortexTools<S> {
    pub(crate) store: Arc<S>,
    pub(crate) cfg: ToolConfig,
    pub(crate) paths: ProjectPaths,
}

// ----- error mapping -----

pub(crate) fn refused(code: &str, hint: impl Into<String>) -> ToolError {
    ToolError::refused(code, &hint.into())
}
pub(crate) fn dom(e: DomainError) -> ToolError {
    match e {
        DomainError::IllegalTransition { from, action } => {
            refused("invalid_state", format!("cannot {action} while the state is `{from}`; check task_get_context for the current state"))
        }
        DomainError::InvalidPlan(issues) => refused("invalid_plan", issues.join("; ")),
        DomainError::Parse(m) | DomainError::Invalid(m) => ToolError::Invalid(m),
    }
}
pub(crate) fn port(e: PortError) -> ToolError {
    match e {
        PortError::Domain(d) => dom(d),
        PortError::NotFound(m) => refused("not_found", m),
        PortError::AlreadyExists(m) => refused("already_exists", m),
        PortError::Io(m) | PortError::Corrupt(m) => ToolError::Internal(m),
    }
}
pub(crate) fn path_err(e: PathRefusal) -> ToolError {
    refused(e.code, e.hint)
}
pub(crate) fn io_err(what: &str, e: std::io::Error) -> ToolError {
    match e.kind() {
        std::io::ErrorKind::NotFound => refused("not_found", format!("{what}: not found")),
        std::io::ErrorKind::PermissionDenied => refused("permission_denied", format!("{what}: {e}")),
        _ => refused("io_error", format!("{what}: {e}")),
    }
}

// ----- argument helpers -----

pub(crate) fn str_arg<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str)
}
pub(crate) fn req_str<'a>(a: &'a Value, k: &str) -> Result<&'a str, ToolError> {
    str_arg(a, k).ok_or_else(|| ToolError::Invalid(format!("`{k}` is required")))
}
pub(crate) fn u64_arg(a: &Value, k: &str) -> Option<u64> {
    a.get(k).and_then(Value::as_u64)
}
pub(crate) fn bool_arg(a: &Value, k: &str) -> Option<bool> {
    a.get(k).and_then(Value::as_bool)
}
pub(crate) fn string_list(a: &Value, k: &str) -> Result<Vec<String>, ToolError> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(v)) => v
            .iter()
            .map(|x| x.as_str().map(str::to_string).ok_or_else(|| ToolError::Invalid(format!("`{k}` must be a list of strings"))))
            .collect(),
        Some(_) => Err(ToolError::Invalid(format!("`{k}` must be a list of strings"))),
    }
}

impl<S: Ports> CortexTools<S> {
    pub fn new(store: Arc<S>, cfg: ToolConfig) -> std::io::Result<Self> {
        let paths = ProjectPaths::new(&cfg.project_root)?;
        Ok(Self { store, cfg, paths })
    }
    pub fn channel_id(&self) -> ChannelId {
        self.cfg.channel.clone()
    }
    pub(crate) fn at(&self) -> &TaskRef {
        &self.cfg.task
    }

    /// Re-authenticated on every call: a revoked channel stops working immediately.
    fn authenticate(&self) -> Result<Channel, ToolError> {
        ChannelRepo::authenticate(&*self.store, self.at(), &self.cfg.channel, &self.cfg.secret)
            .map_err(port)?
            .ok_or_else(|| refused("channel_revoked", "this MCP channel is revoked or unknown; end your turn"))
    }

    pub(crate) fn task(&self) -> Result<Task, ToolError> {
        TaskRepo::get(&*self.store, self.at()).map_err(port)?.ok_or_else(|| refused("not_found", "task not found"))
    }
    pub(crate) fn nodes(&self) -> Result<Vec<Node>, ToolError> {
        NodeRepo::list(&*self.store, self.at()).map_err(port)
    }
    pub(crate) fn node_of(&self, ch: &Channel) -> Result<Node, ToolError> {
        let id = ch.node().ok_or_else(|| refused("no_assignment", "this channel has no assignment"))?;
        NodeRepo::get(&*self.store, self.at(), id).map_err(port)?.ok_or_else(|| refused("not_found", format!("node {id}")))
    }
    pub(crate) fn log(&self, ev: &DomainEvent) -> Result<(), ToolError> {
        EventLog::append(&*self.store, self.at(), ev).map_err(port)
    }
    /// Run an aggregate transition on the task atomically; log the event it emits.
    pub(crate) fn update_task(
        &self,
        mut f: impl FnMut(&mut Task) -> Result<DomainEvent, DomainError>,
    ) -> Result<(Task, DomainEvent), ToolError> {
        let mut ev = None;
        let task = TaskRepo::update(&*self.store, self.at(), &mut |t| {
            ev = Some(f(t)?);
            Ok(())
        })
        .map_err(port)?;
        let ev = ev.expect("closure ran");
        self.log(&ev)?;
        Ok((task, ev))
    }
    pub(crate) fn update_node(
        &self,
        id: &NodeId,
        mut f: impl FnMut(&mut Node) -> Result<DomainEvent, DomainError>,
    ) -> Result<(Node, DomainEvent), ToolError> {
        let mut ev = None;
        let node = NodeRepo::update(&*self.store, self.at(), id, &mut |n| {
            ev = Some(f(n)?);
            Ok(())
        })
        .map_err(port)?;
        let ev = ev.expect("closure ran");
        self.log(&ev)?;
        Ok((node, ev))
    }

    fn dispatch(&self, ch: &Channel, name: &str, a: &Value) -> R {
        match name {
            "plan_submit" => self.plan_submit(a),
            "answer_submit" => self.answer_submit(a),
            "synthesis_submit" => self.synthesis_submit(a),
            "verification_submit" => self.verification_submit(a),
            "user_question_request" => self.user_question_request(a),
            "replan_request" => self.replan_request(a),
            "task_get_context" => self.task_get_context(),
            "list_reports" => self.list_reports(),
            "read_report" => self.read_report(a),
            "create_draft" => self.create_draft(a),
            "read_draft" => self.read_draft(a),
            "draft_write" => self.draft_write(a),
            "write_report" => self.write_report(ch, a),
            "read_skill" => self.read_skill(a),
            "tools_discover" => self.tools_discover(a),
            "project_read" => self.project_read(a),
            "project_search" => self.project_search(a),
            "project_glob" => self.project_glob(a),
            "project_git" => self.project_git(a),
            "read_batch" => self.read_batch(ch, a),
            "result_submit" => self.result_submit(ch, a),
            "ask_question" => self.ask_question(ch, a),
            "scope_request" => self.scope_request(ch, a),
            "escalation_request" => self.escalation_request(ch, a),
            "project_write" => self.project_write(ch, a),
            "project_edit" => self.project_edit(ch, a),
            "project_delete" => self.project_delete(ch, a),
            "project_mkdir" => self.project_mkdir(ch, a),
            "command_run" => self.command_run(ch, a),
            "command_status" => self.command_status(ch, a),
            _ => Err(refused("tool_not_implemented", format!("{name} is not implemented"))),
        }
    }

    /// Authenticate, role-gate, replay or execute (with an idempotency receipt when `request_key` is given).
    fn handle(&self, name: &str, args: Value) -> R {
        let ch = self.authenticate()?;
        if !role_allows(ch.role(), name) {
            return Err(refused("tool_not_permitted", format!("{name} is not available to this role")));
        }
        let key = str_arg(&args, "request_key").filter(|k| !k.is_empty()).map(str::to_string);
        let actor = self.cfg.channel.to_string();
        if let Some(k) = &key {
            if let Some(stored) = RequestReceipts::get(&*self.store, self.at(), &actor, k).map_err(port)? {
                return replay(name, k, &stored);
            }
        }
        let out = self.dispatch(&ch, name, &args)?;
        if let Some(k) = &key {
            let receipt = json!({"tool": name, "text": out.text, "structured": out.structured});
            // Ignoring `false`: a concurrent identical call stored its receipt first.
            RequestReceipts::put(&*self.store, self.at(), &actor, k, &receipt).map_err(port)?;
        }
        Ok(out)
    }

    fn read_batch(&self, ch: &Channel, a: &Value) -> R {
        let calls = a.get("calls").and_then(Value::as_array).ok_or_else(|| ToolError::Invalid("`calls` is required".into()))?;
        let mut results = vec![];
        let mut texts = vec![];
        let mut incomplete = false;
        for c in calls {
            let id = str_arg(c, "id").unwrap_or("?");
            let tool = str_arg(c, "tool").unwrap_or("");
            let args = c.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let outcome = if !is_implemented_tool(tool) {
                Err(refused("tool_not_implemented", format!("{tool} is not implemented")))
            } else if !BATCHABLE.contains(&tool) {
                Err(refused("tool_not_batchable", format!("{tool} cannot run inside read_batch")))
            } else {
                self.dispatch(ch, tool, &args)
            };
            match outcome {
                Ok(o) => {
                    texts.push(format!("## {id} ({tool})\n{}", o.text));
                    results.push(json!({"id": id, "tool": tool, "ok": true, "text": o.text, "structured": o.structured}));
                }
                Err(e) => {
                    incomplete = true;
                    let (code, hint) = match &e {
                        ToolError::Refused { code, hint, .. } => (code.clone(), hint.clone()),
                        ToolError::Invalid(m) => ("invalid_arguments".to_string(), m.clone()),
                        ToolError::Internal(m) => ("internal_error".to_string(), m.clone()),
                    };
                    texts.push(format!("## {id} ({tool})\nerror {code}: {hint}"));
                    results.push(json!({"id": id, "tool": tool, "ok": false, "error": {"code": code, "hint": hint}}));
                }
            }
        }
        Ok(ToolOutput::text(texts.join("\n\n")).with_structured(json!({"results": results, "incomplete": incomplete})))
    }
}

fn replay(name: &str, key: &str, stored: &Value) -> R {
    if stored["tool"].as_str() != Some(name) {
        return Err(refused(
            "request_key_reused",
            format!("request_key `{key}` was already used for `{}`; use a fresh key for a different call", stored["tool"].as_str().unwrap_or("?")),
        ));
    }
    let mut out = ToolOutput::text(stored["text"].as_str().unwrap_or_default());
    if !stored["structured"].is_null() {
        out = out.with_structured(stored["structured"].clone());
    }
    Ok(out)
}

impl<S: Ports + 'static> ToolHandler for CortexTools<S> {
    fn is_implemented(&self, name: &str) -> bool {
        is_implemented_tool(name)
    }
    fn call(&self, name: &str, args: Value) -> R {
        self.handle(name, args)
    }
}


