//! "Ask the owner" for a native permission request (the access mode's decision
//! table, `permission::classify`) and for Cortex's `outside_*` consent cards.
//!
//! An incoming ACP client (for example Zed) answers on its own transport, as before.
//! A native Workspace task has no such client: its request becomes an owner
//! decision of kind `permission` in the task's decisions projection
//! (`cortex_core::permission_decisions`), shown in the Conversation and raised
//! by the notifier like a question. The engine's request stays pending while it
//! is open; the decision is withdrawn when the task pauses or stops, the
//! worker's channel or session ends, or the request is abandoned.
use crate::native_sessions::ClientPermissions;
use cortex_core::{
    channels::{self, Credential},
    permission_decisions as pd,
    store::executor::StoreExecutor,
    CoreError, CoreResult,
};
use cortex_engine::{engine::PermissionDecision, permission};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

/// How the owner answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Owner {
    Allowed,
    Denied,
    /// The desktop decision closed without an answer, with its reason.
    Withdrawn(String),
    /// No owner surface exists for this task.
    Unavailable,
}

const POLL: Duration = Duration::from_millis(200);

async fn recv<T>(r: tokio::sync::oneshot::Receiver<CoreResult<T>>) -> CoreResult<T> {
    r.await
        .map_err(|_| CoreError::Refused("native_host_closed"))?
}

/// Closes a still-open decision when its waiter is dropped (the engine's
/// request ended, the turn was cancelled, the session closed).
struct Guard {
    executor: Arc<StoreExecutor>,
    task: String,
    id: String,
    armed: bool,
}
impl Drop for Guard {
    fn drop(&mut self) {
        if self.armed {
            let (task, id) = (self.task.clone(), self.id.clone());
            let _ = self.executor.publication(move |store| {
                if let Some(changed) = store.file_withdraw_permission(&task, &id, None)? {
                    return Ok(changed);
                }
                store.write(|db| {
                    let state: Option<String> = db
                        .query_row(
                            "SELECT state FROM runtime_tasks WHERE task_id=?",
                            [&task],
                            |r| r.get(0),
                        )
                        .ok();
                    pd::withdraw_tx(db, &task, &id, pd::waiter_drop_reason(state.as_deref()))
                })
            });
        }
    }
}

/// Asks the owner about `card` (an ACP permission request with Allow once and
/// Deny). `details` carries role, operation, paths, reason, access mode and
/// rule for the desktop decision; `request` identifies the engine request.
pub(crate) async fn ask(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    provider: Option<Arc<dyn ClientPermissions>>,
    incoming: Option<String>,
    request: &str,
    card: &Value,
    details: Value,
) -> CoreResult<Owner> {
    ask_bounded(
        executor, credential, provider, incoming, request, card, details, None,
    )
    .await
}

/// [`ask`] for a request with its own wire lifetime: a cancellation or expiry
/// of that request withdraws the open question and settles without an owner
/// decision, so nothing launches afterwards.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ask_bounded(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    provider: Option<Arc<dyn ClientPermissions>>,
    incoming: Option<String>,
    request: &str,
    card: &Value,
    details: Value,
    wire: Option<cortex_engine::broker::CommandRequest>,
) -> CoreResult<Owner> {
    if let (Some(provider), Some(incoming)) = (provider, incoming) {
        let decision = provider.decide(&incoming, card);
        let decided = match wire.clone() {
            Some(wire) => tokio::select! {
                decided = decision => decided,
                code = wire.wait_until_closed() => {
                    return Ok(Owner::Withdrawn(wire_reason(code).into()));
                }
            },
            None => decision.await,
        };
        return Ok(match decided {
            Ok(PermissionDecision::Selected(option))
                if permission::offered_allow(card, &option) =>
            {
                Owner::Allowed
            }
            _ => Owner::Denied,
        });
    }
    let c = credential.clone();
    let prompt = card["toolCall"]["title"].as_str().unwrap_or("").to_owned();
    let request = request.to_owned();
    let opened = recv(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        if !pd::workspace_task_tx(db, &i.task)? {
            return Ok(None);
        }
        let id = pd::open_tx(
            db,
            &i.task,
            i.assignment.as_deref(),
            &c.channel_id,
            &request,
            &prompt,
            &details,
        )?;
        Ok(Some((i.task, id)))
    })?)
    .await?;
    let Some((task, id)) = opened else {
        return Ok(Owner::Unavailable);
    };
    let mut guard = Guard {
        executor: executor.clone(),
        task: task.clone(),
        id: id.clone(),
        armed: true,
    };
    loop {
        tokio::time::sleep(POLL).await;
        let c = credential.clone();
        let (t, q) = (task.clone(), id.clone());
        let seen = recv(executor.read_store(move |store| {
            if let Some(question) = store.file_pending_question(&t, &q)? {
                match question {
                    None => return Ok((None, false, None)),
                    Some(question)
                        if question.dedup_key.starts_with(pd::DEDUP_PREFIX)
                            && question.status != "open" =>
                    {
                        return Ok((Some((question.status, question.answer)), false, None));
                    }
                    Some(_) => {}
                }
            }
            // An open question also needs the current channel and task state
            // from the same snapshot used to decide whether to withdraw it.
            store.read(|db| {
                let state = pd::state_tx(db, &q)?;
                let live = channels::authenticate(db, &c.channel_id, c.secret(), true).is_ok();
                let task_state: Option<String> = db
                    .query_row(
                        "SELECT state FROM runtime_tasks WHERE task_id=?",
                        [&t],
                        |r| r.get(0),
                    )
                    .ok();
                Ok((state, live, task_state))
            })
        })?)
        .await?;
        let (state, live, task_state) = seen;
        match state {
            Some((status, answer)) if status == "answered" => {
                guard.armed = false;
                return Ok(if answer.as_deref() == Some(pd::ALLOWED) {
                    Owner::Allowed
                } else {
                    Owner::Denied
                });
            }
            Some((status, _)) if status != "open" => {
                guard.armed = false;
                return Ok(Owner::Withdrawn(status));
            }
            None => {
                guard.armed = false;
                return Ok(Owner::Withdrawn("missing".into()));
            }
            _ => {}
        }
        let reason = match task_state.as_deref() {
            _ if wire.as_ref().and_then(|w| w.refusal()).is_some() => {
                wire.as_ref().and_then(|w| w.refusal()).map(wire_reason)
            }
            Some("PAUSED") => Some("task_paused"),
            Some("CANCELLED" | "COMPLETED" | "FAILED") | None => Some("task_stopped"),
            _ if !live => Some("session_ended"),
            _ => None,
        };
        if let Some(reason) = reason {
            let (t, q) = (task.clone(), id.clone());
            let withdrawn = recv(executor.publication(move |store| {
                if let Some(changed) = store.file_withdraw_permission(&t, &q, Some(reason))? {
                    return Ok(changed);
                }
                store.write(|db| pd::withdraw_tx(db, &t, &q, reason))
            })?)
            .await;
            guard.armed = false;
            withdrawn?;
            return Ok(Owner::Withdrawn(reason.into()));
        }
    }
}

fn wire_reason(code: &str) -> &'static str {
    match code {
        "command_request_expired_before_start" => "request_expired",
        "command_ingress_overloaded_before_start" => "request_overloaded",
        _ => "request_cancelled",
    }
}

/// A concrete reason for a command request: what it deletes when it is a recognised
/// local deletion, else nothing (the rule's generic reason applies).
fn command_why(request: &Value, command: Option<&str>, ru: bool) -> Option<String> {
    let argv: Vec<String> = request["toolCall"]["rawInput"]["argv"]
        .as_array()?
        .iter()
        .filter_map(|w| w.as_str().map(str::to_owned))
        .collect();
    command?;
    if !crate::native_commands::deletion(&argv) {
        return None;
    }
    let commands = match argv.as_slice() {
        [shell, flag, script, ..]
            if matches!(
                shell.rsplit('/').next(),
                Some("sh" | "bash" | "dash" | "zsh")
            ) && flag == "-c" =>
        {
            crate::native_commands::shell_commands(script)
        }
        _ => vec![argv],
    };
    let targets: Vec<String> = commands
        .iter()
        .filter(|words| {
            words
                .first()
                .is_some_and(|w| w.rsplit('/').next() == Some("rm"))
        })
        .flat_map(|words| words.iter().skip(1))
        .filter(|w| !w.starts_with('-'))
        .take(5)
        .map(|w| cortex_engine::engine::redact(w).chars().take(200).collect())
        .collect();
    Some(match (targets.is_empty(), ru) {
        (false, true) => format!("Удаляет файлы: {}", targets.join(", ")),
        (false, false) => format!("Deletes files: {}", targets.join(", ")),
        (true, true) => "Удаляет файлы (см. команду)".to_owned(),
        (true, false) => "Deletes files (see the command)".to_owned(),
    })
}

/// The owner-facing sentence for an MCP tool-call approval.
fn mcp_why(m: &permission::McpApproval, ru: bool) -> String {
    let unknown = if ru { "не указан" } else { "not named" };
    let server = m.server.as_deref().unwrap_or(unknown);
    let tool = m.tool.as_deref().unwrap_or(unknown);
    let mut why = if ru {
        format!("Движок просит подтвердить вызов MCP-инструмента \"{tool}\" сервера \"{server}\".")
    } else {
        format!("The engine asks to approve a call of MCP tool \"{tool}\" on server \"{server}\".")
    };
    match (&m.arguments, ru) {
        (Some(args), false) => why.push_str(&format!(" Arguments: {args}")),
        (Some(args), true) => why.push_str(&format!(" Аргументы: {args}")),
        (None, false) => why.push_str(" The engine sent no arguments with this approval."),
        (None, true) => why.push_str(" Движок не передал аргументы с этим запросом."),
    }
    if m.tool.is_none() {
        if let Some(message) = &m.message {
            why.push_str(&format!(" ({message})"));
        }
    }
    why
}

/// The decision details for an asked native request.
pub(crate) fn details(request: &Value, role: &str, rule: &str, access: &str, ru: bool) -> Value {
    let command = permission::command_line(request);
    let mcp = permission::mcp_approval(request);
    let mcp_tool = mcp.as_ref().and_then(|m| {
        Some(format!(
            "mcp__{}__{}",
            m.server.as_deref()?,
            m.tool.as_deref()?
        ))
    });
    let why = mcp.as_ref().map(|m| mcp_why(m, ru)).or_else(|| command_why(request, command.as_deref(), ru)).or_else(|| {
        // A run the engine declared with no command text and no path: say so
        // rather than leave an empty card.
        (command.is_none()
            && permission::paths(request).is_empty()
            && permission::operation(request) == "run")
            .then(|| {
                let tool = permission::tool_name(request).unwrap_or("unnamed tool");
                let title: String = request["toolCall"]["title"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect();
                let title = cortex_engine::engine::redact(&title);
                if ru {
                    format!("Движок не указал команду или путь (инструмент {tool}, заголовок \"{title}\"). Запрос нельзя проверить заранее.")
                } else {
                    format!("The engine sent no command text and no path (tool {tool}, title \"{title}\"), so this request cannot be checked in advance.")
                }
            })
    });
    serde_json::json!({
        "command": command,
        "cwd": permission::cwd(request),
        "why": why,
        "role": role,
        "operation": permission::operation(request),
        "paths": permission::paths(request),
        "reason": permission::reason_code(rule),
        "reason_text": permission::ask_reason(rule, ru),
        "language": if ru { "ru" } else { "en" },
        "access": access,
        "rule": rule,
        "tool": permission::tool_name(request).map(str::to_owned).or(mcp_tool),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn deletion_reason_names_the_log_from_a_shell_command() {
        let request = json!({"toolCall":{"rawInput":{"argv":["bash", "-c",
            "test -f Cargo.toml > /var/tmp/ui-rerun-$$.log; rm -f /var/tmp/ui-rerun-$$.log; echo done"]}}});
        assert_eq!(
            super::command_why(&request, Some("bash -c"), true).as_deref(),
            Some("Удаляет файлы: /var/tmp/ui-rerun-$$.log")
        );
    }

    /// An MCP tool-call approval that still reaches the owner names the tool and
    /// server (from Codex's message in a standalone approval) instead of "no command
    /// text and no path", and shows the arguments the reader attached to a
    /// correlated one.
    #[test]
    fn an_mcp_approval_card_names_tool_server_and_arguments() {
        let message = "Allow the playwright MCP server to run tool \"browser_navigate\"?";
        let standalone = json!({"toolCall":{"toolCallId":"elicitation:s:playwright:2","kind":"execute",
            "status":"pending","title":"MCP tool call approval",
            "rawInput":{"serverName":"playwright","description":message,"schema":{"type":"object","properties":{}}}},
            "_meta":{"is_mcp_tool_approval":true},
            "options":[{"optionId":"allow_once","name":"Allow","kind":"allow_once"},
                {"optionId":"cancel","name":"Cancel","kind":"reject_once"}]});
        let d = super::details(
            &standalone,
            "worker-general",
            "native_uncontained",
            "guarded",
            false,
        );
        assert_eq!(
            d["why"],
            "The engine asks to approve a call of MCP tool \"browser_navigate\" on server \"playwright\". The engine sent no arguments with this approval."
        );
        assert_eq!(d["tool"], "mcp__playwright__browser_navigate");
        let card = cortex_engine::permission::owner_card(
            &standalone,
            "worker-general",
            "native_uncontained",
            false,
        );
        let title = card["toolCall"]["title"].as_str().unwrap();
        assert!(
            title.starts_with("Owner decision: worker-general wants to run MCP tool \"browser_navigate\" on server \"playwright\" because"),
            "{title}"
        );
        let mut correlated = json!({"toolCall":{"toolCallId":"call-7","kind":"execute","status":"pending"},
            "_meta":{"is_mcp_tool_approval":true},
            "options":[{"optionId":"allow_once","name":"Allow","kind":"allow_once"}]});
        correlated[cortex_engine::engine::MCP_CALL_DISPLAY] = json!({"server":"playwright","tool":"browser_navigate","arguments":"{\"url\":\"https://example.org/\"}"});
        let d = super::details(
            &correlated,
            "worker-general",
            "native_uncontained",
            "guarded",
            false,
        );
        assert_eq!(
            d["why"],
            "The engine asks to approve a call of MCP tool \"browser_navigate\" on server \"playwright\". Arguments: {\"url\":\"https://example.org/\"}"
        );
        // A message in another form still leaves the server and the engine's text.
        let mut other = standalone.clone();
        other["toolCall"]["rawInput"]["description"] = json!("Run a tool?");
        let d = super::details(
            &other,
            "worker-general",
            "native_uncontained",
            "guarded",
            false,
        );
        assert_eq!(
            d["why"],
            "The engine asks to approve a call of MCP tool \"not named\" on server \"playwright\". The engine sent no arguments with this approval. (Run a tool?)"
        );
        // An ordinary request keeps the no-command sentence.
        let plain = json!({"toolCall":{"kind":"execute","title":"x"}});
        let d = super::details(
            &plain,
            "worker-general",
            "native_uncontained",
            "guarded",
            false,
        );
        assert!(d["why"]
            .as_str()
            .unwrap()
            .starts_with("The engine sent no command text"));
    }

    /// A pending permission decision raises the notifier's `question`
    /// notification, whose click opens that decision in its task.
    #[test]
    fn a_pending_permission_decision_is_a_question_notification() {
        let tasks = [
            json!({"taskId":"t1","description":"Work","phase":"execution","executionId":"e-t1","lastConfirmedAt":"t1"}),
        ];
        let product = json!({"tasks":{"t1":{"title":"Work"}},"sprints":[]});
        let decision = json!({"decisionId":"wd_np_1","kind":"permission","status":"pending",
            "prompt":"Owner decision: worker-backend-dev wants to read /etc/hosts because it reads outside the project",
            "allowedOperations":["decisions.answer"]});
        let decisions = HashMap::from([("t1".to_owned(), vec![decision])]);
        let found = crate::notifier::items("p", &tasks, &product, &decisions, &[]);
        let item = found.iter().find(|i| i.place.id == "t1").unwrap();
        assert_eq!(item.kind, crate::notifier::Kind::Question);
        assert_eq!(
            item.target(),
            json!({"kind":"question","project":"p","task":"t1","decision":"wd_np_1"})
        );
    }

    struct Never;
    impl crate::native_sessions::ClientPermissions for Never {
        fn decide<'a>(
            &'a self,
            _session: &'a str,
            _request: &'a serde_json::Value,
        ) -> cortex_engine::FutureResult<'a, cortex_engine::engine::PermissionDecision> {
            Box::pin(std::future::pending())
        }
    }

    /// A pending owner decision observes its request's own cancellation and
    /// expiry and settles without an answer, so nothing launches afterwards.
    #[tokio::test]
    async fn a_pending_client_decision_settles_when_its_request_is_cancelled_or_expires() {
        use cortex_core::{lifecycle::TaskMachine, ProjectKey, StoreChannel};
        use cortex_engine::broker::CommandRequest;
        use std::time::Duration;
        let root = std::env::temp_dir().join(format!(
            "cortex-ask-wire-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let executor =
            std::sync::Arc::new(cortex_core::store::executor::StoreExecutor::open(key).unwrap());
        let credential = super::recv(
            executor
                .publication(|store| {
                    let owner = TaskMachine::new(store).create("t", "ask fixture", "owner")?;
                    store.write(|db| {
                        db.execute(
                            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                            [],
                        )?;
                        cortex_core::channels::issue_tx(
                            db,
                            "t",
                            &owner,
                            cortex_core::channels::Principal::Coordinator,
                        )
                    })
                })
                .unwrap(),
        )
        .await
        .unwrap();
        let card = json!({"toolCall":{"title":"x"},"options":[]});
        let ask = |wire| {
            super::ask_bounded(
                &executor,
                &credential,
                Some(std::sync::Arc::new(Never)),
                Some("incoming".into()),
                "request",
                &card,
                json!({}),
                Some(wire),
            )
        };
        let (cancel, closed) = tokio::sync::watch::channel(false);
        let wire = CommandRequest::new(closed, Duration::from_secs(60));
        let pending = ask(wire);
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => panic!("settled without a decision or cancellation"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        cancel.send_replace(true);
        let settled = tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .expect("a cancelled request must stop waiting for the owner")
            .unwrap();
        assert_eq!(settled, super::Owner::Withdrawn("request_cancelled".into()));
        let (_keep, closed) = tokio::sync::watch::channel(false);
        let expired = CommandRequest::new(closed, Duration::from_millis(100));
        let settled = tokio::time::timeout(Duration::from_secs(2), ask(expired))
            .await
            .expect("an expired request must stop waiting for the owner")
            .unwrap();
        assert_eq!(settled, super::Owner::Withdrawn("request_expired".into()));
        let _ = std::fs::remove_dir_all(&root);
    }
}
