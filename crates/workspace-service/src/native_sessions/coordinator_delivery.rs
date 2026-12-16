//! Compact only a continuation whose engine history and prior delivery agree.
//! Explicit text (including technical recovery packets) is never parsed or removed.
use super::{CoreResult, Credential, Identity};
use crate::native_attachments::Stored;
use cortex_core::{coordinator_delta, recovery_context};
use rusqlite::Transaction;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, Weak};

/// Read only the runtime's capsule, before combining it with any project or owner text.
pub(super) struct Phase {
    identity: Identity,
    advance: String,
    event: i64,
}

impl Phase {
    pub fn from_capsule(identity: &Identity, capsule: &str) -> Option<Self> {
        let last = capsule.lines().next_back()?;
        let phase = match recovery_context::capsule_kind(capsule) {
            "full" => {
                let context = serde_json::from_str::<Value>(last).ok()?;
                if context["recipient"]["role"] != identity.role
                    || context["recipient"]["attempt"] != identity.attempt
                {
                    return None;
                }
                context.get("pending_phase")?.clone()
            }
            "coordinator_delta" => serde_json::from_str::<Value>(last)
                .ok()?
                .pointer("/context_changes/pending_phase")?
                .clone(),
            "reference" => {
                let body = capsule.lines().nth(1)?.strip_prefix("pending_phase: ")?;
                serde_json::from_str(body).ok()?
            }
            _ => return None,
        };
        Some(Self {
            identity: identity.clone(),
            advance: phase.get("advance")?.as_str()?.to_owned(),
            event: phase.get("readiness_event")?.as_i64()?,
        })
    }
}

/// Each policy belongs to one channel. Only the dispatched prompt keeps a
/// strong reference, so a queued write cannot inherit a later turn's phase.
#[derive(Default)]
pub(super) struct ShownPhase(Mutex<Weak<Binding>>);

type Binding = Mutex<Option<Phase>>;
pub(super) struct Snapshot(Weak<Binding>);

impl ShownPhase {
    pub fn bind(&self, phase: Phase) -> ActivePhase {
        let active = ActivePhase(Arc::new(Mutex::new(Some(phase))));
        *self.0.lock().unwrap() = Arc::downgrade(&active.0);
        active
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot(self.0.lock().unwrap().clone())
    }

    pub fn cancel(&self) {
        if let Some(active) = self.snapshot().0.upgrade() {
            active.lock().unwrap().take();
        }
    }
}

pub(super) struct ActivePhase(Arc<Binding>);

impl Drop for ActivePhase {
    fn drop(&mut self) {
        self.0.lock().unwrap().take();
    }
}

impl Snapshot {
    pub fn readiness_event(&self, identity: &Identity, advance: &str) -> Option<i64> {
        let active = self.0.upgrade()?;
        let guard = active.lock().unwrap();
        let phase = guard.as_ref()?;
        (&phase.identity == identity && phase.advance == advance).then_some(phase.event)
    }
}

/// Only one successful delivery on the issuing channel acknowledges a page.
/// A change of owner invalidates a late reply even if it says end_turn.
pub(super) fn confirm_results(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    page: (i64, i64, i64),
    delivery: &str,
    reply: i64,
) -> CoreResult<()> {
    use cortex_core::lifecycle::{
        event_tx,
        worker_results::{CHANNEL_EVENT, SETTLED_EVENT},
    };
    let (revision, after, through) = page;
    let issued: bool = db.query_row(
        "SELECT count(*)=1 FROM runtime_events e
          JOIN trusted_channels c ON c.task_id=e.task_id AND c.channel_id=?2
          JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
          JOIN runtime_events a ON a.task_id=c.task_id AND a.type='NATIVE_ATTEMPT_DELIVERY'
             AND a.actor='runtime' AND a.id>e.id AND a.id<?4
             AND json_extract(a.payload_json,'$.attempt')=c.attempt_id
             AND json_extract(a.payload_json,'$.capsule_delivery')=?9
          JOIN capsule_deliveries d ON d.id=?9 AND d.task_id=c.task_id
             AND d.recipient='coordinator' AND d.state='delivery_confirmed'
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type=?3 AND e.id<?4
           AND NOT EXISTS(SELECT 1 FROM task_stopped t WHERE t.task_id=c.task_id)
           AND json_extract(e.payload_json,'$.channel_id')=?2
           AND json_extract(e.payload_json,'$.revision')=?5
           AND json_extract(e.payload_json,'$.after')=?6
           AND json_extract(e.payload_json,'$.through')=?7
           AND NOT EXISTS(SELECT 1 FROM runtime_events s WHERE s.task_id=?1
              AND s.type=?8 AND s.actor='runtime' AND json_extract(s.payload_json,'$.channel_id')=?2)",
        (task, channel, CHANNEL_EVENT, reply, revision, after, through, SETTLED_EVENT, delivery),
        |r| r.get(0),
    )?;
    if issued {
        event_tx(
            db,
            task,
            SETTLED_EVENT,
            json!({
                "channel_id":channel, "revision":revision, "after":after, "through":through,
                "settled_event":reply, "capsule_delivery":delivery
            }),
        )?;
    }
    Ok(())
}

pub(super) struct Delivery {
    pub id: String,
    pub capsule: String,
    pub through: Option<i64>,
    pub prior: Option<Context>,
}

pub(super) fn prepare(
    db: &Transaction<'_>,
    credential: &Credential,
    identity: &Identity,
    main: bool,
    continued: bool,
) -> CoreResult<Delivery> {
    let through = main
        .then(|| coordinator_delta::cursor_tx(db, &identity.task))
        .transpose()?;
    if main && continued {
        let session = identity
            .session
            .as_deref()
            .ok_or(super::CoreError::Refused("session_missing"))?;
        if let Some(delta) =
            coordinator_delta::prepare_tx(db, &identity.task, &credential.channel_id, session)?
        {
            let previous: Option<String> = db.query_row(
                "SELECT json_extract(payload_json,'$.coordinator_context_sha256')
                 FROM runtime_events WHERE task_id=? AND id=? AND actor='runtime'
                    AND type='NATIVE_TURN_SETTLED'",
                (&identity.task, delta.settled_event),
                |row| row.get(0),
            )?;
            let id = recovery_context::delta_delivery_tx(db, credential, &delta.prompt)?;
            return Ok(Delivery {
                id,
                capsule: delta.prompt,
                through: Some(delta.through),
                prior: Some(
                    previous
                        .and_then(|v| serde_json::from_str(&v).ok())
                        .unwrap_or_default(),
                ),
            });
        }
    }
    // A reference alone cannot establish a new baseline after compaction
    // or an upgrade from a version that did not record confirmed boundaries.
    let (id, capsule) = if main && continued {
        recovery_context::coordinator_full_tx(db, credential)?
    } else {
        recovery_context::delivery_tx(db, credential)?
    };
    let through = through.filter(|_| recovery_context::capsule_kind(&capsule) == "full");
    Ok(Delivery {
        id,
        capsule,
        through,
        prior: None,
    })
}

// Only the runtime can separate the automatic reminder from its current
// limits and other required additions. No substring of owner input is a flag.
pub(super) fn brief<'a>(text: &'a str, suffix: Option<&'a str>, delta: bool) -> &'a str {
    if delta {
        suffix.unwrap_or(text)
    } else {
        text
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Context {
    project: String,
    attachments: Vec<String>,
}

impl Context {
    pub fn filter(&self, prior: &Self, stored: &mut Vec<Stored>) -> bool {
        let mut digests = self.attachments.iter();
        stored.retain(|_| {
            !digests
                .next()
                .is_some_and(|digest| prior.attachments.contains(digest))
        });
        prior.project != self.project
    }
}

pub(super) fn context(
    skills: &str,
    rules: &str,
    stored: &[Stored],
    caps: cortex_engine::engine::PromptCapabilities,
) -> CoreResult<Context> {
    let digest = |v: Value| -> CoreResult<String> {
        Ok(crate::native_project::digest(&serde_json::to_vec(&v)?))
    };
    let attachments = stored
        .iter()
        .map(|item| {
            digest(json!([
                item.key,
                item.kind,
                item.name,
                item.uri,
                item.mime,
                item.sha256,
                caps.image,
                caps.embedded_context
            ]))
        })
        .collect::<CoreResult<Vec<_>>>()?;
    Ok(Context {
        project: digest(json!([skills, rules]))?,
        attachments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_snapshot_expires_with_its_prompt_even_if_the_same_phase_is_shown_again() {
        let identity = Identity {
            task: "task".into(),
            attempt: "attempt".into(),
            principal: "coordinator".into(),
            epoch: 1,
            role: "coordinator".into(),
            profile: None,
            stage: None,
            read_only: false,
            assignment: None,
            session: Some("session".into()),
        };
        let phase = || Phase {
            identity: identity.clone(),
            advance: "review".into(),
            event: 42,
        };
        let shown = ShownPhase::default();
        let before = shown.snapshot();
        let active = shown.bind(phase());
        let first = shown.snapshot();
        assert_eq!(before.readiness_event(&identity, "review"), None);
        assert_eq!(first.readiness_event(&identity, "review"), Some(42));
        assert_eq!(first.readiness_event(&identity, "verification"), None);
        let mut changed = identity.clone();
        changed.epoch += 1;
        assert_eq!(first.readiness_event(&changed, "review"), None);
        drop(active);
        let _active = shown.bind(phase());
        assert_eq!(first.readiness_event(&identity, "review"), None);
        let second = shown.snapshot();
        assert_eq!(second.readiness_event(&identity, "review"), Some(42));
        shown.cancel();
        assert_eq!(second.readiness_event(&identity, "review"), None);
    }

    #[test]
    fn only_unchanged_rules_and_verified_attachments_are_omitted() {
        let item = |key: &str, hash: &str| Stored {
            kind: "text".into(),
            mime: None,
            uri: None,
            name: None,
            sha256: hash.into(),
            key: key.into(),
            bytes: Vec::new(),
        };
        let caps = Default::default();
        let prior = context(
            "skills",
            "rules",
            &[item("a", "old"), item("b", "same")],
            caps,
        )
        .unwrap();
        let mut stored = vec![item("b", "same"), item("a", "updated"), item("c", "new")];
        let current = context("skills", "updated rules", &stored, caps).unwrap();
        assert!(current.filter(&prior, &mut stored));
        assert_eq!(
            stored.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(),
            ["a", "c"]
        );
        let unchanged = context("skills", "updated rules", &stored, caps).unwrap();
        assert!(!unchanged.filter(&current, &mut stored));
        assert!(stored.is_empty());
    }
    #[test]
    fn only_a_trusted_continuation_can_drop_the_repeated_reminder() {
        let original = "Continue from retained state.\n\nlimits: {}";
        assert_eq!(brief(original, Some("limits: {}"), true), "limits: {}");
        assert_eq!(brief(original, Some("limits: {}"), false), original);
        assert_eq!(brief(original, None, true), original);
        assert_eq!(brief("technical packet", None, true), "technical packet");
    }
}
