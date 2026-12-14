//! Dedicated, closed stream methods. Neither exposes a general RPC tunnel.
use crate::{
    client::{dispatch, ClientError, ClientReply},
    model::{ExecutionKey, ReadIdentity, ReadScope, StoreInput, Version},
};
#[cfg(all(unix, feature = "remote"))]
use serde::Deserialize;
use serde_json::json;
#[cfg(all(unix, feature = "remote"))]
use serde_json::Value;
use std::time::Duration;
use workspace_client::{
    frames::{read_frame, write_frame},
    Connector, Stream,
};
use workspace_protocol::{
    events::{ResyncRequired, StreamKey},
    read::{HistoryFollowRequest, HistoryRow, ReadPage},
};

pub(crate) struct HistoryStream {
    pub key: ExecutionKey,
    request: HistoryFollowRequest,
    stream: Option<Stream>,
    generation: Option<String>,
    cursor: Option<String>,
    through: Option<Version>,
}

impl HistoryStream {
    pub(crate) fn new(
        key: ExecutionKey,
        request: HistoryFollowRequest,
    ) -> Result<Self, ClientError> {
        if request.validate().is_err()
            || request.project_id != key.task.project.project_id.as_str()
            || request.task_id != key.task.task_id.as_str()
            || request.execution_id != key.execution_id.as_str()
        {
            return Err(dispatch::refused(
                "history_request_refused",
                "history_request_refused",
            ));
        }
        Ok(Self {
            key,
            generation: request.generation.clone(),
            cursor: request.cursor.clone(),
            request,
            stream: None,
            through: None,
        })
    }

    pub(crate) async fn next(
        &mut self,
        connector: &dyn Connector,
        read: &mut ReadIdentity,
    ) -> Result<(ClientReply, bool), ClientError> {
        if self.stream.is_none() {
            let stream = tokio::time::timeout(Duration::from_secs(5), async {
                let mut stream = connector.connect().await.map_err(|_| ClientError::Disconnected)?;
                write_frame(&mut stream, &json!({
                    "jsonrpc":"2.0","id":"history","method":"native.history.follow","params":self.request,
                })).await.map_err(|_| ClientError::Disconnected)?;
                let ack = read_frame(&mut stream).await.map_err(|_| ClientError::Disconnected)?;
                if ack != json!({"jsonrpc":"2.0","id":"history","result":{"subscribed":true}}) {
                    return Err(dispatch::refused("history_refused", "history_refused"));
                }
                Ok(stream)
            }).await.map_err(|_| ClientError::Disconnected)??;
            self.stream = Some(stream);
        }
        let mut frame = read_frame(self.stream.as_mut().expect("opened history stream"))
            .await
            .map_err(|_| ClientError::Disconnected)?;
        let event = &frame["params"];
        if frame["jsonrpc"] != "2.0"
            || frame["method"] != "service.event"
            || frame.get("id").is_some()
            || event["projectId"] != self.request.project_id
            || event["taskId"] != self.request.task_id
            || event["executionId"] != self.request.execution_id
        {
            return Err(ClientError::InvalidMessage);
        }
        if event["type"] == "native_history_resync" {
            let reason = event["reason"]
                .as_str()
                .filter(|reason| dispatch::valid_id(reason))
                .ok_or(ClientError::InvalidMessage)?
                .to_owned();
            read.service_generation.clone_from(&self.generation);
            // This notice invalidates the whole project cursor. An execution
            // scope is only valid for a normal conversation frame.
            read.scope = ReadScope::Project(self.key.task.project.clone());
            return Ok((
                dispatch::store(StoreInput::Resync {
                    read: read.clone(),
                    notice: ResyncRequired {
                        stream_key: StreamKey::Project {
                            project_id: self.request.project_id.clone(),
                        },
                        generation: self.generation.clone().unwrap_or_default(),
                        reason,
                    },
                }),
                true,
            ));
        }
        if event["type"] != "native_history_page" {
            return Err(ClientError::InvalidMessage);
        }
        let generation = event["generation"]
            .as_str()
            .filter(|value| dispatch::valid_id(value))
            .ok_or(ClientError::InvalidMessage)?
            .to_owned();
        if self
            .generation
            .as_ref()
            .is_some_and(|expected| expected != &generation)
            || event.get("fromCursor").is_none()
            || event["fromCursor"] != json!(self.cursor)
        {
            return Err(ClientError::InvalidMessage);
        }
        let through: Version = dispatch::decode(event["throughSequence"].clone())?;
        if self.through.is_some_and(|before| through < before) {
            return Err(ClientError::InvalidMessage);
        }
        workspace_protocol::validate("HistoryPage", &event["page"])
            .map_err(|_| ClientError::InvalidMessage)?;
        let page: ReadPage<HistoryRow> = dispatch::decode(frame["params"]["page"].take())?;
        // The follow advances by the service's confirmed tail, not by a
        // page/earlier cursor. An explicitly empty tail clears the bookmark.
        if let Some(cursor) = &page.tail_cursor {
            if !cursor.starts_with("nt1.")
                || cursor.len() > 256
                || cursor.chars().any(char::is_whitespace)
            {
                return Err(ClientError::InvalidMessage);
            }
        }
        let decisions = frame["params"]
            .as_object_mut()
            .and_then(|params| params.remove("decisions"))
            .map(|value| {
                crate::store::wire::follow_decisions(
                    value,
                    &self.key.execution_id,
                    through,
                    page.decision_revision.as_deref(),
                )
                .map_err(|_| ClientError::InvalidMessage)
            })
            .transpose()?;
        self.cursor.clone_from(&page.tail_cursor);
        self.generation = Some(generation.clone());
        self.through = Some(through);
        read.service_generation = Some(generation);
        read.high_watermark = Some(through);
        read.version = Some(page.high_watermark);
        Ok((dispatch::conversation(read, page, decisions), false))
    }
}

/// A bounded set of owner moments. The app owns presentation and the seen ledger.
#[cfg(all(unix, feature = "remote"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moment {
    pub kind: MomentKind,
    pub fingerprint: String,
    pub title: String,
    pub target: MomentTarget,
}

#[cfg(all(unix, feature = "remote"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MomentKind {
    Question,
    Stop,
    Access,
    Planning,
    Result,
    Failed,
    Paused,
    Stalled,
}

#[cfg(all(unix, feature = "remote"))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MomentTarget {
    Question {
        project: String,
        task: String,
        decision: String,
    },
    Planning {
        project: String,
        sprint: String,
        decision: String,
    },
    Result {
        project: String,
        task: String,
    },
    Task {
        project: String,
        task: String,
    },
    Sprint {
        project: String,
        sprint: String,
    },
}

#[cfg(all(unix, feature = "remote"))]
fn moments(event: &Value) -> Option<Vec<Moment>> {
    if event["type"] != "notification_moments" {
        return None;
    }
    Some(
        event["moments"]
            .as_array()?
            .iter()
            .take(200)
            .filter_map(|row| {
                let fingerprint = row["fingerprint"].as_str().filter(|s| {
                    (8..=64).contains(&s.len()) && s.bytes().all(|byte| byte.is_ascii_hexdigit())
                })?;
                if !workspace_client::policy::notification_target(&row["target"]) {
                    return None;
                }
                let title: String = row["title"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(120)
                    .collect();
                let title = title.trim();
                Some(Moment {
                    kind: dispatch::decode(row["kind"].clone()).ok()?,
                    fingerprint: fingerprint.to_ascii_lowercase(),
                    title: if title.is_empty() {
                        "A task".into()
                    } else {
                        title.into()
                    },
                    target: dispatch::decode(row["target"].clone()).ok()?,
                })
            })
            .collect(),
    )
}

#[cfg(all(unix, feature = "remote"))]
pub(crate) async fn watch_moments(
    connector: &workspace_client::RemoteConnector,
    sender: &tokio::sync::mpsc::Sender<super::remote::MomentState>,
) {
    use super::remote::MomentState;
    let retry = Duration::from_secs(2);
    let mut wait = retry;
    loop {
        if sender.send(MomentState::Connecting).await.is_err() {
            return;
        }
        let mut held = false;
        let mut refused = false;
        if let Ok(Ok((mut stream, ack))) =
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut stream = connector.connect().await.map_err(|_| ())?;
                write_frame(&mut stream, &json!({
                "jsonrpc":"2.0","id":"moments","method":"notifications.subscribe","params":{}
            })).await.map_err(|_| ())?;
                let ack = read_frame(&mut stream).await.map_err(|_| ())?;
                Ok::<_, ()>((stream, ack))
            })
            .await
        {
            if ack["jsonrpc"] == "2.0" && ack["id"] == "moments" {
                refused = ack["error"]["message"] == workspace_remote::REFUSED_MESSAGE
                    && ack.get("result").is_none();
                held = ack["result"]["subscribed"] == true && ack.get("error").is_none();
                if held {
                    while let Ok(frame) = read_frame(&mut stream).await {
                        if frame["jsonrpc"] != "2.0"
                            || frame["method"] != "service.event"
                            || frame.get("id").is_some()
                        {
                            break;
                        }
                        let Some(snapshot) = moments(&frame["params"]) else {
                            break;
                        };
                        if sender.send(MomentState::Snapshot(snapshot)).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
        wait = if refused {
            if sender.send(MomentState::Refused).await.is_err() {
                return;
            }
            Duration::from_secs(300)
        } else if held {
            retry
        } else {
            (wait * 2).min(Duration::from_secs(60))
        };
        tokio::time::sleep(wait).await;
    }
}
