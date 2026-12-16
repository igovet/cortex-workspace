//! A coordinator may retry loading its history only after confirmed
//! process and relay shutdown, a durable wait marker and a new claim.
use super::{
    channels, engine_error, receive, CorePolicy, Credential, Engine, Error, Session, SessionRoute,
};
use cortex_engine::{broker::RelayEntry, engine::Replay};
use serde_json::{json, Value};

#[derive(Default)]
pub(super) struct Continuation {
    reason: Option<&'static str>,
    previous_model: Option<String>,
    claimed_session: Option<String>,
    retry_session: Option<String>,
    claimed_access: Option<String>,
    instructions_changed: bool,
    switch_unavailable: bool,
    replay: Replay,
    load_supported: bool,
}

impl Continuation {
    pub(super) async fn load(
        &mut self,
        engine: &Engine,
        policy: &CorePolicy,
        route: &SessionRoute,
        instructions: &str,
        servers: &[RelayEntry],
        meta: &Option<Value>,
    ) -> cortex_engine::Result<Option<Session>> {
        if self.reason.is_some() {
            return Ok(None);
        }
        self.load_supported = engine.supports_load_session();
        if !self.load_supported {
            if self.retry_session.is_some() {
                return Err(Error::Refused("load_unsupported"));
            }
            self.reason = Some("load_unsupported");
            return Ok(None);
        }
        let Some(cwd) = policy.root.to_str().map(str::to_owned) else {
            self.reason = Some("checkout_unavailable");
            return Ok(None);
        };
        let c = policy.credential.clone();
        let kind = policy.engine.name();
        let worktree = policy.worktree.clone();
        let checkout = policy.worktree_receipt();
        let instructions = instructions.to_owned();
        let connection = route.connection.clone();
        let (claim, access) = receive(
            policy
                .executor
                .write(move |db| {
                    let i = channels::authenticate(db, &c.channel_id, c.secret(), false)?;
                    let access = cortex_core::access::current(db, &i.task)?;
                    let claim = cortex_core::coordinator_resume::claim_tx(
                        db,
                        &i.task,
                        &c.channel_id,
                        kind,
                        &cwd,
                        worktree.as_deref(),
                        &instructions,
                        i.read_only,
                        checkout.as_ref(),
                        &connection,
                    )?;
                    Ok((claim, access))
                })
                .map_err(engine_error)?,
        )
        .await
        .map_err(engine_error)?;
        let candidate = match claim {
            Ok(candidate) => candidate,
            Err(reason)
                if self.retry_session.is_some()
                    || matches!(
                        reason,
                        "session_already_continued"
                            | "predecessor_not_settled"
                            | "unresolved_effects"
                            | "invalid_coordinator_channel"
                    ) =>
            {
                return Err(Error::Refused(reason))
            }
            Err(reason) => {
                self.reason = Some(reason);
                return Ok(None);
            }
        };
        if self
            .retry_session
            .as_ref()
            .is_some_and(|id| id != &candidate.session)
        {
            return Err(Error::Refused("load_session_id_mismatch"));
        }
        self.previous_model = Some(candidate.model);
        self.claimed_session = Some(candidate.session.clone());
        match engine
            .load_session_with_meta(
                &candidate.session,
                &policy.root,
                servers.to_vec(),
                meta.clone(),
                route.deadline,
            )
            .await
        {
            Ok((session, replay)) => {
                self.replay = replay;
                self.switch_unavailable = self.previous_model.as_deref()
                    != Some(route.model.as_str())
                    && excludes_model(&session.config_options(), &route.model);
                self.instructions_changed = candidate.instructions_changed;
                self.claimed_access = Some(access);
                self.reason = Some("resumed");
                Ok(Some(session))
            }
            Err(Error::Refused("load_session_not_found")) => {
                self.reason = Some("session_not_found");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn resumed(&self) -> bool {
        self.reason == Some("resumed")
    }

    pub(super) fn refresh_instructions(&self) -> bool {
        self.resumed() && self.instructions_changed
    }

    pub(super) fn needs_model_confirmation(&self) -> bool {
        self.previous_model.is_some()
    }

    pub(super) fn confirm_model(&self, options: &Value, model: &str) -> cortex_engine::Result<()> {
        let mut models = options
            .as_array()
            .ok_or(Error::Protocol)?
            .iter()
            .filter(|option| option["id"] == "model");
        if models.next().is_some_and(|o| o["currentValue"] == model) && models.next().is_none() {
            Ok(())
        } else {
            Err(Error::Protocol)
        }
    }

    // Called only for a settled process whose channel never became ready.
    pub(super) async fn interrupted(
        &mut self,
        policy: &CorePolicy,
        phase: &'static str,
        error: &Error,
    ) -> super::CoreResult<bool> {
        let Some(session) = self.claimed_session.as_ref() else {
            return Ok(false);
        };
        if self.resumed()
            && phase == "configure_model"
            && matches!(error, Error::Invalid)
            && self.switch_unavailable
        {
            self.reason = Some("model_switch_unsupported");
            return Ok(false);
        }
        // A failed replacement before binding must not consume the old claim
        // forever. Recheck the source on the next launch, even after a loss.
        let reason = if self.reason.is_some() && !self.resumed() {
            "replacement_start_failed"
        } else {
            wait_reason(phase, error)
        };
        let channel = policy.credential.channel_id.clone();
        let event =
            json!({"channel_id":channel, "session":session, "phase":phase, "reason":reason});
        receive(policy.executor.write(move |db| {
            let task: String = db.query_row(
                "SELECT task_id FROM trusted_channels WHERE channel_id=?",
                [&channel],
                |row| row.get(0),
            )?;
            super::lifecycle::event_tx(db, &task, "COORDINATOR_SESSION_WAITING", event)?;
            Ok(())
        })?)
        .await?;
        self.retry_session = self.claimed_session.take();
        self.reason = None;
        self.claimed_access = None;
        Ok(true)
    }

    pub(super) fn switch_unsupported(&self) -> bool {
        self.reason == Some("model_switch_unsupported")
    }

    pub(super) fn access(&self) -> Option<String> {
        self.claimed_access.clone().filter(|_| self.resumed())
    }

    pub(super) fn event(&self, credential: &Credential, session: &Session, model: &str) -> Value {
        json!({
            "channel_id":credential.channel_id, "session":session.id(), "model":model,
            "previous_model":self.previous_model, "load_supported":self.load_supported,
            "path":if self.resumed() {"resumed"} else {"fresh"}, "reason":self.reason,
            "replayed_updates":self.replay.updates, "replayed_requests":self.replay.requests,
            "replay_executed":0
        })
    }
}

// An incomplete or malformed option list is not proof that switching
// is unavailable. Accept both flat and grouped ACP select options.
fn excludes_model(options: &Value, requested: &str) -> bool {
    fn valid_id(id: &Value) -> bool {
        id.as_str().is_some_and(|v| !v.is_empty() && v.trim() == v)
    }
    fn flat(entries: &[Value], requested: &str) -> bool {
        !entries.is_empty()
            && entries.iter().all(|entry| {
                entry.get("group").is_none()
                    && entry.get("options").is_none()
                    && valid_id(&entry["value"])
                    && entry["value"] != requested
            })
    }
    let Some(list) = options.as_array() else {
        return false;
    };
    let mut models = list.iter().filter(|o| o["id"] == "model");
    let Some(entries) = models.next().and_then(|m| m["options"].as_array()) else {
        return false;
    };
    models.next().is_none()
        && !entries.is_empty()
        && (flat(entries, requested)
            || entries.iter().all(|entry| {
                valid_id(&entry["group"])
                    && entry.get("value").is_none()
                    && entry["options"]
                        .as_array()
                        .is_some_and(|group| flat(group, requested))
            }))
}

fn wait_reason(phase: &str, error: &Error) -> &'static str {
    match (phase, error) {
        (_, Error::Refused("load_session_id_mismatch")) => "load_session_id_mismatch",
        (_, Error::Rpc(-32000)) => "load_auth_required",
        (_, Error::ProviderLimit { .. }) => "load_provider_limit",
        (_, Error::Closed | Error::Io) => "load_transport_closed",
        ("configure_model", Error::Unknown) => "loaded_model_timeout",
        ("configure_model", Error::Rpc(_)) => "model_switch_refused",
        ("configure_model", _) => "model_switch_unconfirmed",
        ("configure", _) => "loaded_parameters_incompatible",
        ("access_mode", _) => "loaded_mode_unconfirmed",
        (_, Error::Unknown | Error::Refused(super::TURN_START_TIMEOUT)) => "load_timeout",
        (_, Error::Protocol) => "load_protocol_error",
        _ => "load_refused",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switching_requires_an_observed_model_list() {
        let grouped = json!([{"id":"model","options":[
            {"group":"available","options":[{"value":"old"}]}
        ]}]);
        assert!(excludes_model(&grouped, "new"));
        assert!(!excludes_model(&grouped, "old"));
        let flat = json!([{"id":"model","options":[{"value":"old"}]}]);
        assert!(excludes_model(&flat, "new"));
        assert!(!excludes_model(&flat, "old"));
        for list in [
            json!([]),
            json!([{"id":"model","options":[]}]),
            json!([{"id":"model","options":[{}]}]),
            json!([{"id":"model","options":[{"value":" "}]}]),
            json!([{"id":"model","options":[{"value":"old"},{"value":" new "}]}]),
            json!([{"id":"model","options":[{"options":[{"value":"old"}]}]}]),
            json!([{"id":"model","options":[{"group":" ","options":[{"value":"old"}]}]}]),
            json!([{"id":"model","options":[{"group":"g","options":[{"value":" "}]}]}]),
            json!([{"id":"model","options":[{"value":"old"},{"group":"g","options":[{"value":"other"}]}]}]),
        ] {
            assert!(!excludes_model(&list, "new"));
        }
    }
    #[test]
    fn ambiguous_load_errors_preserve_the_history() {
        for (error, reason) in [
            (Error::Rpc(-32002), "load_refused"),
            (Error::Rpc(-32000), "load_auth_required"),
            (Error::Rpc(-32603), "load_refused"),
            (Error::Closed, "load_transport_closed"),
            (Error::Unknown, "load_timeout"),
            (Error::Protocol, "load_protocol_error"),
            (
                Error::Refused("load_session_id_mismatch"),
                "load_session_id_mismatch",
            ),
        ] {
            assert_eq!(wait_reason("session_load", &error), reason);
        }
        assert_eq!(
            wait_reason("configure_model", &Error::Rpc(-32603)),
            "model_switch_refused"
        );
    }
}
