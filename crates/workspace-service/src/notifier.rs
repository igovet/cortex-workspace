//! Desktop notifications raised by the service, so they arrive while no window is open.
//!
//! Runtime deltas identify individual tasks. Startup, a stream gap and owner-state
//! invalidations reconcile the project. Each notification is replaced or withdrawn only
//! when the underlying owner moment changes.
//!
//! A notification goes to `org.freedesktop.Notifications` on the owner's session bus with the
//! installed desktop entry and the default action. A click arrives here as
//! `ActivationToken`/`ActionInvoked` for an id the service raised. If a desktop window is
//! connected it receives the target as a `notification_open` service event and answers with
//! `notifications.opened`, which hands it the activation token so the window raises itself;
//! if none answers within two seconds the service starts the desktop app through the user
//! manager with the token as `DESKTOP_STARTUP_ID`/`XDG_ACTIVATION_TOKEN`, keeping the target
//! for the new window's `notifications.take` (single use, one minute). Without a session bus
//! (a headless machine) nothing is raised and `service.status` says so.
//!
//! One kind is also looked at on a timer: a working task that has made no progress for the
//! owner's threshold (3 hours unless the window reports another, `stallHours`) is announced
//! once per progress interval (see `progress`). Each working
//! task has its own next deadline. The runtime records `NO_PROGRESS_NOTIFIED` with its
//! numbers without changing the task's state.
use crate::session_bus::{self, Arg, Bus, Message};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "native_progress.rs"]
pub(crate) mod progress;
#[path = "native_time_breakdown.rs"]
pub(crate) mod time_breakdown;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// Changes arriving together are read once.
const SETTLE: Duration = Duration::from_millis(400);
/// How long a window has to claim a click before the app is started instead.
const CLAIM: Duration = Duration::from_secs(2);
/// How long a started window may take to collect its target.
const PENDING: Duration = Duration::from_secs(60);
/// A window's report of what it shows holds this long unless renewed.
const FOCUS_TTL: Duration = Duration::from_secs(90);
/// The newest item states remembered as announced.
const SEEN_LIMIT: usize = 1000;
/// Bound on ids and tokens taken from the window or the bus.
const MAX_ID: usize = 256;
const MAX_TOKEN: usize = 512;
/// The no-progress thresholds the owner can choose, in hours, and the default.
const STALL_HOURS: [u32; 4] = [1, 2, 3, 6];
const STALL_DEFAULT: u32 = 3;
/// A task still stuck is announced again after this long.

/// Retry an unreadable scope without a busy loop.
const RETRY: Duration = Duration::from_secs(30);
/// The moments one snapshot for paired phones carries at most.
const MOMENTS_LIMIT: usize = 200;
/// A moment's title on a phone, in characters.
const MOMENT_TITLE: usize = 120;

/// The moments that need the owner, one setting each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Question,
    Stop,
    Result,
    Failed,
    Planning,
    Paused,
    /// A working task that has made no progress for the owner's threshold.
    Stalled,
}
impl Kind {
    pub(crate) const ALL: [Kind; 7] = [
        Kind::Question,
        Kind::Stop,
        Kind::Result,
        Kind::Failed,
        Kind::Planning,
        Kind::Paused,
        Kind::Stalled,
    ];
    fn summary(self) -> &'static str {
        match self {
            Kind::Question => "Question waiting",
            Kind::Stop => "Task stopped: your decision",
            Kind::Result => "Result ready for review",
            Kind::Failed => "Task failed",
            Kind::Planning => "Planning question waiting",
            Kind::Paused => "Sprint paused",
            Kind::Stalled => "No progress",
        }
    }
}

/// A task or sprint of one project: what one notification is about.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Place {
    pub project: String,
    pub sprint: bool,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Item {
    pub kind: Kind,
    pub place: Place,
    pub decision: Option<String>,
    pub label: String,
    pub detail: Option<String>,
    /// The item's state: a new state is a new notification for the same place.
    pub state: String,
}
impl Item {
    /// What the window opens; the same closed shapes the desktop shell validates.
    pub(crate) fn target(&self) -> Value {
        let p = &self.place;
        match (self.kind, &self.decision) {
            (Kind::Question | Kind::Stop, Some(d)) => {
                json!({"kind":"question","project":p.project,"task":p.id,"decision":d})
            }
            (Kind::Planning, Some(d)) => {
                json!({"kind":"planning","project":p.project,"sprint":p.id,"decision":d})
            }
            (Kind::Result, _) => json!({"kind":"result","project":p.project,"task":p.id}),
            _ if p.sprint => json!({"kind":"sprint","project":p.project,"sprint":p.id}),
            _ => json!({"kind":"task","project":p.project,"task":p.id}),
        }
    }
    /// Access cards have their own slots: neither a question nor another
    /// access card for the same task may replace or hide one.
    fn slot(&self) -> (Place, Option<String>) {
        (
            self.place.clone(),
            self.state.strip_prefix("oa:").map(str::to_owned),
        )
    }
    fn summary(&self) -> &'static str {
        if self.state.starts_with("mcp:") {
            return "MCP sign-in needed";
        }
        if self.state.starts_with("oa:") {
            "Task needs access"
        } else {
            self.kind.summary()
        }
    }
    fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.place.project,
            if self.place.sprint { "s" } else { "t" },
            self.place.id,
            self.state
        )
    }
    fn body(&self) -> String {
        let clean = |s: &str, n: usize| -> String {
            s.chars().filter(|c| !c.is_control()).take(n).collect()
        };
        let mut body = escape(&clean(&self.label, 200));
        if let Some(detail) = &self.detail {
            body.push('\n');
            body.push_str(&escape(&clean(&plain_detail(detail), 300)));
        }
        body
    }
}

/// One owner moment as a paired phone reads it (`notifications.subscribe`): its kind, an
/// opaque fingerprint of its state, the task or sprint title and the closed target the
/// desktop opens. Never a detail, a question body, a path or a runtime id beyond the target.
pub(crate) fn moment(item: &Item) -> Value {
    use sha2::{Digest, Sha256};
    let kind = if item.state.starts_with("oa:") {
        Value::from("access")
    } else {
        serde_json::to_value(item.kind).unwrap_or(Value::Null)
    };
    let title: String = item
        .label
        .chars()
        .filter(|c| !c.is_control())
        .take(MOMENT_TITLE)
        .collect();
    let digest = format!("{:x}", Sha256::digest(item.fingerprint().as_bytes()));
    json!({"kind":kind,"fingerprint":&digest[..32],"title":title,"target":item.target()})
}

/// Notification text is read by the owner: a bare internal code becomes a
/// generic sentence, and a snake_case code inside a sentence is spelled out.
/// Tokens touching `/` or `.` (paths, file names) are kept as written.
fn plain_detail(detail: &str) -> String {
    let code = |w: &str| {
        w.contains('_')
            && w.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    let trimmed = detail.trim().trim_end_matches('.');
    if code(trimmed) {
        return "Open it to see what is needed.".into();
    }
    let mut out = String::with_capacity(detail.len());
    let mut word = String::new();
    let mut prev: Option<char> = None;
    let flush = |word: &mut String, out: &mut String, next: Option<char>, prev: Option<char>| {
        let pathlike = matches!(prev, Some('/' | '.')) || next == Some('/');
        if !pathlike && code(word) {
            out.push_str(&word.replace('_', " "));
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    let chars: Vec<char> = detail.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_alphanumeric() || c == '_' {
            if word.is_empty() {
                prev = i.checked_sub(1).map(|j| chars[j]);
            }
            word.push(c);
        } else {
            let next_after = chars.get(i + 1).copied();
            // A '.' followed by a letter is a file extension: keep the word.
            let ext = c == '.' && next_after.is_some_and(|n| n.is_ascii_alphanumeric());
            if ext {
                out.push_str(&word);
                word.clear();
            } else {
                flush(&mut word, &mut out, Some(c), prev);
            }
            out.push(c);
        }
    }
    flush(&mut word, &mut out, None, prev);
    out
}
/// Notification bodies can be markup; project text is plain.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}
fn first_line(text: &str, limit: usize) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(if line.chars().count() > limit {
        format!("{}…", line.chars().take(limit).collect::<String>())
    } else {
        line.to_owned()
    })
}

/// The owner moments of one project, from its runtime tasks (`tasks.page` items), its owner
/// board (`product.board`) and the decisions of the tasks with an open question.
pub(crate) fn items(
    project: &str,
    tasks: &[Value],
    product: &Value,
    decisions: &HashMap<String, Vec<Value>>,
    cards: &[crate::native_owner_actions::Open],
) -> Vec<Item> {
    let records = &product["tasks"];
    let sprints: Vec<&Value> = product["sprints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| {
            s["archivedAt"].is_null()
                && !s
                    .get("deleting")
                    .is_some_and(|d| !d.is_null() && *d != false)
        })
        .collect();
    // A queue-driven sprint accepts its members' results itself; one it cannot accept pauses the
    // sprint, which is its own notification.
    let automatic: HashSet<&str> = sprints
        .iter()
        .filter(|s| crate::machine::queue_driven_mode(s))
        .flat_map(|s| {
            s["taskIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    let unattended: HashSet<&str> = sprints
        .iter()
        .filter(|s| s["runMode"] == "automatic")
        .flat_map(|s| {
            s["taskIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    // A sprint's planning task is part of its sprint, never an owner moment of its own.
    let planning: HashSet<&str> = product["sprints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["planningTaskId"].as_str())
        .collect();
    let mut out = Vec::new();
    for t in tasks {
        let Some(id) = t["taskId"].as_str().filter(|id| id_ok(id)) else {
            continue;
        };
        let record = &records[id];
        if !record["archive"].is_null()
            || record["purged"] == true
            || record["retiredPlanner"] == true
            || planning.contains(id)
        {
            continue;
        }
        let place = Place {
            project: project.into(),
            sprint: false,
            id: id.into(),
        };
        let label = record["title"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| first_line(t["description"].as_str().unwrap_or(""), 80))
            .unwrap_or_else(|| "A task".into());
        let settled = matches!(record["status"].as_str(), Some("ready_to_merge" | "done"))
            || !record["closedAs"].is_null();
        let mut has_access_card = false;
        for card in cards
            .iter()
            .filter(|c| c.task.as_deref() == Some(id) && id_ok(&c.id))
        {
            let Some(task_execution) = t["executionId"].as_str() else {
                continue;
            };
            // The card's task id alone cannot distinguish a superseded execution.
            if settled || card.execution.as_deref() != Some(task_execution) {
                continue;
            }
            has_access_card = true;
            out.push(Item {
                kind: Kind::Stop,
                state: format!("oa:{}", card.id),
                decision: None,
                detail: Some(
                    crate::native_owner_actions::access(&card.service)
                        .title
                        .into(),
                ),
                place: place.clone(),
                label: label.clone(),
            });
        }
        let pending = decisions.get(id).into_iter().flatten().find(|d| {
            d["status"] == "pending"
                && d["decisionId"].as_str().is_some_and(id_ok)
                && !(t["automaticContinuation"].is_object() && d["runtimeStop"] == true)
        });
        let execution = t["executionId"].as_str().unwrap_or("");
        let at = t["lastConfirmedAt"].as_str().unwrap_or("");
        let item = if let Some(d) = pending {
            let decision = d["decisionId"].as_str().unwrap().to_owned();
            let stop = d["runtimeStop"] == true;
            Some(Item {
                kind: if stop { Kind::Stop } else { Kind::Question },
                state: format!("q:{decision}"),
                decision: Some(decision),
                detail: stop
                    .then(|| d["headline"].as_str().map(str::to_owned))
                    .flatten(),
                place,
                label,
            })
        } else {
            match t["phase"].as_str() {
                Some("result") if !settled && !automatic.contains(id) => Some(Item {
                    kind: Kind::Result,
                    state: format!("r:{execution}:{at}"),
                    decision: None,
                    detail: None,
                    place,
                    label,
                }),
                Some("failed" | "blocked")
                    if !settled && !has_access_card && !unattended.contains(id) =>
                {
                    Some(Item {
                        kind: Kind::Failed,
                        state: format!("f:{execution}:{at}"),
                        decision: None,
                        detail: None,
                        place,
                        label,
                    })
                }
                _ => None,
            }
        };
        out.extend(item);
    }
    for s in sprints {
        let Some(id) = s["id"].as_str().filter(|id| id_ok(id)) else {
            continue;
        };
        let place = Place {
            project: project.into(),
            sprint: true,
            id: id.into(),
        };
        let label = s["title"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("Sprint")
            .to_owned();
        let asked_now =
            s["planningTaskId"].as_str().and_then(|task| {
                decisions.get(task).into_iter().flatten().find(|d| {
                    d["status"] == "pending" && d["decisionId"].as_str().is_some_and(id_ok)
                })
            });
        if let Some(d) = asked_now.filter(|_| s["planning"] == "planning") {
            // The planning task asks the owner: the sprint's planning question.
            let decision = d["decisionId"].as_str().unwrap().to_owned();
            out.push(Item {
                kind: Kind::Planning,
                state: format!("pq:{decision}"),
                decision: Some(decision),
                detail: None,
                place,
                label,
            });
        } else if s["planning"] == "question" {
            let asked: Vec<&Value> = s["conversation"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["kind"] == "question")
                .collect();
            let decision = asked
                .last()
                .and_then(|m| m["id"].as_str())
                .filter(|d| id_ok(d))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("planning-{}", asked.len()));
            out.push(Item {
                kind: Kind::Planning,
                state: format!("pq:{}", asked.len()),
                decision: Some(decision),
                detail: None,
                place,
                label,
            });
        } else if s["queueState"] == "paused" {
            let hold = &s["automaticQueue"];
            // A Hybrid or Automatic queue hold notifies only when the owner acts next;
            // one the runtime rechecks or an agent fixes is not the owner's moment.
            let automatic =
                s["runMode"] == "automatic" || s["runMode"] == "hybrid" && hold.is_object();
            if automatic
                && (hold["needsOwner"] != true
                    || hold["nextActor"]
                        .as_str()
                        .is_some_and(|actor| actor != "owner"))
            {
                continue;
            }
            let reason = if automatic {
                hold["reason"]
                    .as_str()
                    .or_else(|| s["pauseReason"].as_str())
            } else {
                s["pauseReason"].as_str()
            };
            let Some(reason) = reason.filter(|r| !r.trim().is_empty()) else {
                continue;
            };
            // The owner's own pause, closing and deletion, and Manual mode's stop after each
            // result (that result is its own notification), are not news to the owner.
            if reason == "This sprint is in manual mode."
                || reason == "Paused by you"
                || reason == "Sprint closed by you"
                || reason.starts_with("Deletion pending")
            {
                continue;
            }
            out.push(Item {
                kind: Kind::Paused,
                state: if automatic {
                    format!(
                        "p:{}:{}:{reason}",
                        hold["code"].as_str().unwrap_or_default(),
                        hold["taskId"].as_str().unwrap_or_default()
                    )
                } else {
                    format!("p:{reason}")
                },
                decision: None,
                detail: Some(reason.to_owned()),
                place,
                label,
            });
        }
    }
    out
}

/// A working task's no-progress moment: its item, its runtime task and the numbers the
/// runtime records when it is announced (`NO_PROGRESS_NOTIFIED`).
#[derive(Debug)]
pub(crate) struct Stall {
    pub item: Item,
    pub runtime: String,
    pub numbers: Value,
    pub since: i64,
    pub announced: bool,
}
/// Elapsed time in the current progress interval once the chosen threshold is crossed.
fn stall_elapsed(since: i64, now: i64, hours: u32) -> Option<i64> {
    let elapsed = now.saturating_sub(since);
    (hours > 0 && elapsed >= i64::from(hours) * 3_600_000).then_some(elapsed)
}

fn stall_state(runtime: &str, since: i64) -> String {
    format!("np:{runtime}:{since}")
}

fn stall_announced(
    db: &rusqlite::Connection,
    runtime: &str,
    since: i64,
) -> cortex_core::CoreResult<bool> {
    // Older receipts carry only the delivery time and elapsed duration. A receipt
    // delivered before the current interval crossed its threshold belongs to an older interval.
    Ok(db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM runtime_events
        WHERE task_id=?1 AND type='NO_PROGRESS_NOTIFIED' AND
         (json_extract(payload_json,'$.stalled_since_ms')=?2 OR
          (json_extract(payload_json,'$.stalled_since_ms') IS NULL AND
           {} >= ?2 + json_extract(payload_json,'$.threshold_hours') * 3600000)))",
            progress::AT_MS
        ),
        (runtime, since),
        |r| r.get(0),
    )?)
}

fn record_stall_tx(
    db: &rusqlite::Transaction<'_>,
    runtime: &str,
    since: i64,
    numbers: Value,
) -> cortex_core::CoreResult<()> {
    if !stall_announced(db, runtime, since)? {
        cortex_core::lifecycle::event_tx(db, runtime, "NO_PROGRESS_NOTIFIED", numbers)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn stall_keys(working: &[progress::Working], now: i64, hours: u32) -> BTreeSet<String> {
    working
        .iter()
        .filter_map(|w| {
            let since = w.spend.stalled_since?;
            stall_elapsed(since, now, hours)?;
            Some(format!("{}|{since}", w.task))
        })
        .collect()
}
/// The no-progress moments of one project's working tasks: never a sprint's planning task, an
/// archived or settled task, or one that has another owner moment (`taken`).
pub(crate) fn stalls(
    project: &str,
    tasks: &[Value],
    product: &Value,
    working: &[progress::Working],
    taken: &BTreeSet<Place>,
    now: i64,
    hours: u32,
) -> Vec<Stall> {
    let records = &product["tasks"];
    let planning: HashSet<&str> = product["sprints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["planningTaskId"].as_str())
        .collect();
    let mut out = Vec::new();
    for w in working {
        let Some(t) = tasks.iter().find(|t| t["taskId"] == w.task.as_str()) else {
            continue;
        };
        let record = &records[&w.task];
        let settled = matches!(record["status"].as_str(), Some("ready_to_merge" | "done"))
            || !record["closedAs"].is_null();
        if !id_ok(&w.task)
            || !record["archive"].is_null()
            || record["purged"] == true
            || settled
            || planning.contains(w.task.as_str())
        {
            continue;
        }
        let place = Place {
            project: project.into(),
            sprint: false,
            id: w.task.clone(),
        };
        let (Some(since), false) = (w.spend.stalled_since, taken.contains(&place)) else {
            continue;
        };
        let spend = &w.spend;
        let Some(elapsed) = stall_elapsed(since, now, hours) else {
            continue;
        };
        if let Some(command) = spend
            .open_command
            .as_ref()
            .filter(|command| command.operation == "outside_command")
        {
            let age = (now - command.started_at).max(0);
            let detail = if command.process_registered {
                format!(
                    "Waiting for an outside command result. The runtime recorded its process start, but process liveness is unconfirmed. Command age: {}. {}",
                    progress::duration(age),
                    progress::summary(spend)
                )
            } else {
                format!(
                    "Waiting for an outside command result. The runtime has no process-start record, so launch status is unconfirmed. Command age: {}. {}",
                    progress::duration(age),
                    progress::summary(spend)
                )
            };
            out.push(Stall {
                item: Item {
                    kind: Kind::Stalled,
                    place,
                    decision: None,
                    label: "Waiting for an outside command result.".into(),
                    detail: Some(detail),
                    state: stall_state(&w.runtime, since),
                },
                runtime: w.runtime.clone(),
                since,
                announced: w.announced,
                numbers: json!({"threshold_hours":hours,"stalled_ms":elapsed,"round":0,"stalled_since_ms":since,
                    "working_ms":spend.working_ms,"sessions":spend.sessions(),"turns":spend.turns(),
                    "reported_turns":spend.reported_turns(),"tokens":spend.tokens(),"failures":spend.reasons.len(),
                    "open_command":true,"command_process_registered":command.process_registered,
                    "command_age_ms":age}),
            });
            continue;
        }
        let title = record["title"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| first_line(t["description"].as_str().unwrap_or(""), 80))
            .unwrap_or_else(|| "A task".into());
        let spend = &w.spend;
        out.push(Stall {
            item: Item {
                kind: Kind::Stalled,
                place,
                decision: None,
                label: format!(
                    "{title} has made no progress for {} h.",
                    elapsed / 3_600_000
                ),
                detail: Some(progress::summary(spend)),
                state: stall_state(&w.runtime, since),
            },
            runtime: w.runtime.clone(),
                since,
                announced: w.announced,
            numbers: json!({"threshold_hours":hours,"stalled_ms":elapsed,"round":0,"stalled_since_ms":since,
                "working_ms":spend.working_ms,"sessions":spend.sessions(),"turns":spend.turns(),
                "reported_turns":spend.reported_turns(),"tokens":spend.tokens(),"failures":spend.reasons.len()}),
        });
    }
    out
}

#[derive(Debug)]
struct Shown {
    id: u32,
    state: String,
    target: Value,
    token: Option<String>,
}

/// What the notification server must do after one project was read.
#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    Raise { item: Item, replaces: u32 },
    Withdraw { id: u32 },
}

/// This service's notifications that can still be clicked, and the item states already announced.
#[derive(Debug, Default)]
pub(crate) struct Book {
    shown: BTreeMap<(Place, Option<String>), Shown>,
    seen: VecDeque<String>,
    seen_set: HashSet<String>,
    seen_revision: u64,
}
impl Book {
    fn see(&mut self, fingerprint: String) {
        if self.seen_set.insert(fingerprint.clone()) {
            self.seen_revision += 1;
            self.seen.push_back(fingerprint);
            while self.seen.len() > SEEN_LIMIT {
                if let Some(old) = self.seen.pop_front() {
                    self.seen_set.remove(&old);
                }
            }
        }
    }
    /// Undo a provisional announcement when the notification server did not accept it.
    ///
    /// `plan_scope` records an item before the D-Bus call so concurrent passes cannot
    /// queue duplicates.  A failed call is not a delivered notification, though, and
    /// must remain eligible for the retry pass.
    fn unsee(&mut self, fingerprint: &str) {
        if self.seen_set.remove(fingerprint) {
            self.seen.retain(|seen| seen != fingerprint);
            self.seen_revision += 1;
        }
    }
    /// One complete read of `project`. `prime` marks everything as already announced without
    /// raising anything (the first start, so an upgrade does not announce every open item).
    #[cfg(test)]
    pub(crate) fn plan(
        &mut self,
        project: &str,
        items: Vec<Item>,
        focus: Option<&Place>,
        enabled: &BTreeSet<Kind>,
        prime: bool,
    ) -> Vec<Action> {
        self.plan_scope(project, None, items, focus, enabled, prime)
    }

    fn plan_scope(
        &mut self,
        project: &str,
        places: Option<&BTreeSet<Place>>,
        items: Vec<Item>,
        focus: Option<&Place>,
        enabled: &BTreeSet<Kind>,
        prime: bool,
    ) -> Vec<Action> {
        let current: BTreeMap<_, Item> = items
            .into_iter()
            .filter(|i| i.place.project == project)
            .map(|i| (i.slot(), i))
            .collect();
        let mut actions = Vec::new();
        let gone: Vec<_> = match places {
            Some(places) => places
                .iter()
                .flat_map(|place| {
                    self.shown
                        .range((place.clone(), None)..)
                        .take_while(|(slot, _)| slot.0 == *place)
                        .map(|(slot, _)| slot)
                })
                .filter(|slot| !current.contains_key(*slot))
                .cloned()
                .collect(),
            None => self
                .shown
                .keys()
                .filter(|slot| slot.0.project == project && !current.contains_key(*slot))
                .cloned()
                .collect(),
        };
        for place in gone {
            if let Some(shown) = self.shown.remove(&place) {
                actions.push(Action::Withdraw { id: shown.id });
            }
        }
        for (place, item) in current {
            let fingerprint = item.fingerprint();
            let looked_at = focus == Some(&place.0);
            if looked_at || prime || !enabled.contains(&item.kind) {
                // Looking at it is seeing it; so is a kind the owner turned off.
                self.see(fingerprint);
                if looked_at || !enabled.contains(&item.kind) {
                    if let Some(shown) = self.shown.remove(&place) {
                        actions.push(Action::Withdraw { id: shown.id });
                    }
                }
                continue;
            }
            if self.seen_set.contains(&fingerprint) {
                // Announced before. A notification for an older state of it gives way.
                if self
                    .shown
                    .get(&place)
                    .is_some_and(|s| s.state != item.state)
                {
                    let shown = self.shown.remove(&place).unwrap();
                    actions.push(Action::Withdraw { id: shown.id });
                }
                continue;
            }
            self.see(fingerprint);
            let replaces = self.shown.get(&place).map_or(0, |s| s.id);
            actions.push(Action::Raise { item, replaces });
        }
        actions
    }
    /// The server's id for a raised item.
    pub(crate) fn raised(&mut self, item: &Item, id: u32) {
        if id == 0 {
            return;
        }
        self.shown.retain(|_, s| s.id != id);
        self.shown.insert(
            item.slot(),
            Shown {
                id,
                state: item.state.clone(),
                target: item.target(),
                token: None,
            },
        );
    }
    pub(crate) fn token(&mut self, id: u32, token: &str) {
        let usable = !token.is_empty()
            && token.len() <= MAX_TOKEN
            && token.chars().all(|c| c.is_ascii_graphic());
        if let Some(shown) = self.shown.values_mut().find(|s| s.id == id) {
            shown.token = usable.then(|| token.to_owned());
        }
    }
    /// A click on the body of one of this service's notifications, once.
    pub(crate) fn invoked(&mut self, id: u32, action: &str) -> Option<(Value, Option<String>)> {
        if action != "default" {
            return None;
        }
        let place = self
            .shown
            .iter()
            .find(|(_, s)| s.id == id)
            .map(|(p, _)| p.clone())?;
        let shown = self.shown.remove(&place)?;
        Some((shown.target, shown.token))
    }
    pub(crate) fn closed(&mut self, id: u32) {
        self.shown.retain(|_, s| s.id != id);
    }
    fn seen_list(&self) -> Vec<String> {
        self.seen.iter().cloned().collect()
    }
}

/// A click waiting for a window to claim it, and a target kept for a window being started.
#[derive(Debug, Default)]
pub(crate) struct Handoff {
    waiting: Option<(String, Value, Option<String>, Instant)>,
    pending: Option<(Value, Instant)>,
    next: u64,
}
impl Handoff {
    pub(crate) fn clicked(&mut self, target: Value, token: Option<String>, now: Instant) -> String {
        self.next += 1;
        let nonce = format!("nc{:016x}{}", random(), self.next);
        self.waiting = Some((nonce.clone(), target, token, now));
        nonce
    }
    /// A window claims the click: it gets the activation token and the click is done.
    pub(crate) fn opened(&mut self, nonce: &str) -> Option<Option<String>> {
        match self.waiting.take() {
            Some((n, _, token, _)) if n == nonce => Some(token),
            other => {
                self.waiting = other;
                None
            }
        }
    }
    /// No window claimed it in time: the app is started and the target kept for it.
    pub(crate) fn unclaimed(&mut self, nonce: &str, now: Instant) -> Option<Option<String>> {
        match self.waiting.take() {
            Some((n, target, token, _)) if n == nonce => {
                self.pending = Some((target, now));
                Some(token)
            }
            other => {
                self.waiting = other;
                None
            }
        }
    }
    /// The started window's target, once, while it is fresh.
    pub(crate) fn take(&mut self, now: Instant) -> Option<Value> {
        let (target, at) = self.pending.take()?;
        (now.duration_since(at) < PENDING).then_some(target)
    }
}
fn random() -> u64 {
    let mut bytes = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = io::Read::read_exact(&mut f, &mut bytes);
    }
    u64::from_le_bytes(bytes)
}

/// What a desktop window reports: the task or sprint on view in the focused window (if any)
/// and the kinds the owner wants. Exactly these fields.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    pub focused: Option<ReportPlace>,
    pub kinds: Vec<Kind>,
    /// The no-progress threshold in hours (one of `STALL_HOURS`), when the window names one.
    #[serde(default, rename = "stallHours")]
    pub stall_hours: Option<u32>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportPlace {
    pub project: String,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub sprint: Option<String>,
}
#[cfg(test)]
pub(crate) fn report(params: Value) -> io::Result<(Option<Place>, BTreeSet<Kind>)> {
    report_with_threshold(params).map(|(place, kinds, _)| (place, kinds))
}
/// `report` with the no-progress threshold the window named, if any.
pub(crate) fn report_with_threshold(
    params: Value,
) -> io::Result<(Option<Place>, BTreeSet<Kind>, Option<u32>)> {
    let bad = || crate::failure("invalid_params");
    // `focused` is always named, null when no task or sprint is on view.
    if params.get("focused").is_none() {
        return Err(bad());
    }
    let r: Report = serde_json::from_value(params).map_err(|_| bad())?;
    if r.stall_hours.is_some_and(|h| !STALL_HOURS.contains(&h)) {
        return Err(bad());
    }
    let stall = r.stall_hours;
    let place = match r.focused {
        None => None,
        Some(p) => {
            let (sprint, id) = match (p.task, p.sprint) {
                (Some(t), None) => (false, t),
                (None, Some(s)) => (true, s),
                _ => return Err(bad()),
            };
            if !id_ok(&p.project) || !id_ok(&id) {
                return Err(bad());
            }
            Some(Place {
                project: p.project,
                sprint,
                id,
            })
        }
    };
    Ok((place, r.kinds.into_iter().collect(), stall))
}

/// The command that starts the desktop app through the user manager, so it runs in the
/// graphical session's environment rather than the service's.
pub(crate) fn launch_command(token: Option<&str>) -> Vec<String> {
    let channel = workspace_protocol::channel::current();
    let mut argv: Vec<String> = [
        "systemd-run",
        "--user",
        "--collect",
        "--quiet",
        "--no-block",
    ]
    .map(str::to_owned)
    .into();
    if let Some(token) = token.filter(|t| {
        !t.is_empty() && t.len() <= MAX_TOKEN && t.chars().all(|c| c.is_ascii_graphic())
    }) {
        argv.push(format!("--setenv=DESKTOP_STARTUP_ID={token}"));
        argv.push(format!("--setenv=XDG_ACTIVATION_TOKEN={token}"));
    }
    argv.push("--".into());
    let installed = PathBuf::from("/usr/bin").join(&channel.desktop_binary);
    argv.push(if installed.is_file() {
        installed.to_string_lossy().into_owned()
    } else {
        channel.desktop_binary.clone()
    });
    argv
}

#[derive(Default)]
struct Inner {
    book: Book,
    handoff: Handoff,
    focus: Option<(Place, Instant)>,
    enabled: Option<BTreeSet<Kind>>,
    /// The owner's no-progress threshold in hours; `STALL_DEFAULT` until a window names one.
    stall_hours: Option<u32>,
    product: HashMap<String, Product>,
    deadlines: Deadlines,
    /// No saved state yet: the first read of each project only records what is open.
    first: bool,
    primed: BTreeSet<String>,
    /// Started by the real service: projects are read for moments, with or without a bus.
    running: bool,
    /// Per project, the moments its last read found, for paired phones.
    moments: BTreeMap<Place, Vec<Value>>,
    saved_state: Option<Vec<u8>>,
    saved_key: Option<(u64, BTreeSet<Kind>, u32)>,
    #[cfg(test)]
    writes: usize,
    bus: Option<Arc<Bus>>,
    server: Option<String>,
    status: &'static str,
    state_file: Option<PathBuf>,
}

/// The service's notifier. Inactive (and silent) until the real service starts it.
#[derive(Default)]
pub(crate) struct Notifier {
    inner: Mutex<Inner>,
    dirty: Mutex<BTreeMap<String, Scope>>,
    #[cfg(test)]
    reads: TestReads,
    wake: tokio::sync::Notify,
    /// Every project's moments as one snapshot (`{"moments":[…]}`), for paired phones.
    moments: tokio::sync::watch::Sender<Value>,
}
impl Notifier {
    /// The moments snapshot and its later changes (`notifications.subscribe`).
    pub(crate) fn moments(&self) -> tokio::sync::watch::Receiver<Value> {
        self.moments.subscribe()
    }
    fn publish_moments(
        &self,
        inner: &mut Inner,
        project: &str,
        places: Option<&BTreeSet<Place>>,
        found: &[Item],
    ) {
        let mut next = BTreeMap::<Place, Vec<Value>>::new();
        for item in found {
            next.entry(item.place.clone())
                .or_default()
                .push(moment(item));
        }
        let mut changed = false;
        match places {
            Some(places) => {
                for place in places {
                    let before = inner.moments.get(place);
                    let after = next.remove(place);
                    if before != after.as_ref() {
                        changed = true;
                        if let Some(after) = after {
                            inner.moments.insert(place.clone(), after);
                        } else {
                            inner.moments.remove(place);
                        }
                    }
                }
            }
            None => {
                let previous: BTreeMap<_, _> = inner
                    .moments
                    .range(
                        Place {
                            project: project.into(),
                            sprint: false,
                            id: String::new(),
                        }..,
                    )
                    .take_while(|(place, _)| place.project == project)
                    .map(|(place, items)| (place.clone(), items.clone()))
                    .collect();
                if previous != next {
                    changed = true;
                    for place in previous.keys() {
                        inner.moments.remove(place);
                    }
                    inner.moments.extend(next);
                }
            }
        }
        if changed {
            let all: Vec<_> = inner
                .moments
                .values()
                .flatten()
                .take(MOMENTS_LIMIT)
                .cloned()
                .collect();
            self.moments.send_if_modified(|current| {
                let next = json!({"moments": all});
                if *current == next {
                    return false;
                }
                *current = next;
                true
            });
        }
    }
    pub(crate) fn status(&self) -> Value {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        json!({"state": if inner.status.is_empty() { "not_started" } else { inner.status }})
    }
    fn raising(&self) -> bool {
        self.inner.lock().map(|i| i.bus.is_some()).unwrap_or(false)
    }
    /// Reconcile changes to owner state that are independent of runtime task deltas.
    pub(crate) fn touch(&self, project: &str) {
        self.queue(project, Scope::Project);
    }

    fn queue(&self, project: &str, scope: Scope) {
        if !id_ok(project) || !self.inner.lock().is_ok_and(|i| i.running) {
            return;
        }
        if let Ok(mut dirty) = self.dirty.lock() {
            match dirty.entry(project.to_owned()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(scope);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().merge(scope)
                }
            }
        }
        self.wake.notify_one();
    }
    fn enabled(inner: &Inner) -> BTreeSet<Kind> {
        inner
            .enabled
            .clone()
            .unwrap_or_else(|| Kind::ALL.into_iter().collect())
    }
    fn stall_hours(inner: &Inner) -> u32 {
        inner.stall_hours.unwrap_or(STALL_DEFAULT)
    }
    fn save(inner: &mut Inner) {
        let Some(path) = &inner.state_file else {
            return;
        };
        let key = (
            inner.book.seen_revision,
            Self::enabled(inner),
            Self::stall_hours(inner),
        );
        if inner.saved_key.as_ref() == Some(&key) {
            return;
        }
        let value = json!({"kinds": key.1, "seen": inner.book.seen_list(), "stallHours": key.2});
        let Ok(bytes) = serde_json::to_vec(&value) else {
            return;
        };
        if inner.saved_state.as_deref() != Some(&bytes) {
            if write_private(path, &bytes).is_err() {
                return;
            }
            #[cfg(test)]
            {
                inner.writes += 1;
            }
            inner.saved_state = Some(bytes);
        }
        inner.saved_key = Some(key);
    }
}
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    io::Write::write_all(&mut file, bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)
}

#[derive(Clone, Debug, PartialEq)]
enum Scope {
    Tasks(BTreeSet<String>),
    Project,
}

impl Scope {
    fn merge(&mut self, other: Self) {
        match (self, other) {
            (Self::Tasks(tasks), Self::Tasks(more)) => tasks.extend(more),
            (current, Self::Project) => *current = Self::Project,
            _ => {}
        }
    }
}

async fn wait_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn changed_scope(event: &Value) -> Option<(&str, Scope)> {
    let project = event["projectId"].as_str()?;
    match event["type"].as_str()? {
        "native_resync" | "invalidation" => Some((project, Scope::Project)),
        "project_state" if event["movingHistory"] != true => Some((project, Scope::Project)),
        "native_delta" => {
            let Some(changes) = event["batch"]["changes"].as_array() else {
                return Some((project, Scope::Project));
            };
            if changes.iter().any(|change| change["kind"] == "project") {
                return Some((project, Scope::Project));
            }
            let hints = event["taskChanges"].as_array();
            let tasks: BTreeSet<_> = changes
                .iter()
                .filter(|change| change["kind"] == "task")
                .filter_map(|change| change["id"].as_str().filter(|id| id_ok(id)))
                .filter(|id| {
                    // Host history alone cannot open a question or move the runtime's
                    // progress clock. Missing hints fall back to the scoped read.
                    !hints.into_iter().flatten().any(|hint| {
                        hint["taskId"] == *id
                            && hint["history"] == true
                            && hint["card"] == false
                            && hint["decisions"] == false
                            && hint["result"] == false
                    })
                })
                .map(str::to_owned)
                .collect();
            (!tasks.is_empty()).then_some((project, Scope::Tasks(tasks)))
        }
        _ => None,
    }
}

/// A task's owner-side fields and sprint membership from the last reconciliation.
/// Targeted reads use these indexed fields without invoking the product board.
#[derive(Default)]
struct Product {
    records: HashMap<String, Value>,
    sprints: Vec<Value>,
    memberships: HashMap<String, Vec<usize>>,
    planners: HashMap<String, Vec<usize>>,
}

impl Product {
    fn new(value: &Value) -> Self {
        let mut product = Self::default();
        for (task, record) in value["tasks"].as_object().into_iter().flatten() {
            product.records.insert(task.clone(), json!({
                "title":record["title"],"archive":(!record["archive"].is_null()).then_some(true),
                "purged":record["purged"],"retiredPlanner":record["retiredPlanner"],
                "closedAs":record["closedAs"],"status":record["status"],
            }));
        }
        for sprint in value["sprints"].as_array().into_iter().flatten() {
            let index = product.sprints.len();
            if let Some(task) = sprint["planningTaskId"].as_str() {
                product.planners.entry(task.into()).or_default().push(index);
            }
            for task in sprint["taskIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                product
                    .memberships
                    .entry(task.into())
                    .or_default()
                    .push(index);
            }
            let questions: Vec<_> = sprint["conversation"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|message| message["kind"] == "question")
                .map(|message| json!({"kind":"question","id":message["id"]}))
                .collect();
            product.sprints.push(json!({
                "id":sprint["id"],"title":sprint["title"],"planningTaskId":sprint["planningTaskId"],
                "planning":sprint["planning"],"queueState":sprint["queueState"],
                "pauseReason":sprint["pauseReason"],"automaticQueue":sprint["automaticQueue"],
                "archivedAt":sprint["archivedAt"],"deleting":sprint["deleting"],
                "runMode":sprint["runMode"],"conversation":questions,
            }));
        }
        product
    }

    fn task(&self, task: &str) -> Value {
        let planner = self.planners.get(task).into_iter().flatten().copied();
        let member = self.memberships.get(task).into_iter().flatten().copied();
        let mut sprints = BTreeMap::new();
        for index in planner.chain(member) {
            let mut sprint = self.sprints[index].clone();
            if self
                .memberships
                .get(task)
                .is_some_and(|members| members.contains(&index))
            {
                sprint["taskIds"] = json!([task]);
            }
            sprints.insert(index, sprint);
        }
        json!({"tasks":{task:self.records.get(task)}, "sprints":sprints.into_values().collect::<Vec<_>>()})
    }

    fn places(&self, project: &str, task: &str) -> BTreeSet<Place> {
        std::iter::once(Place {
            project: project.into(),
            sprint: false,
            id: task.into(),
        })
        .chain(
            self.planners
                .get(task)
                .into_iter()
                .flatten()
                .filter_map(|&index| self.sprints[index]["id"].as_str())
                .map(|id| Place {
                    project: project.into(),
                    sprint: true,
                    id: id.into(),
                }),
        )
        .collect()
    }
}

#[derive(Default)]
struct Deadlines {
    by_task: BTreeMap<Place, i64>,
    by_time: BTreeSet<(i64, Place)>,
}

impl Deadlines {
    fn set(&mut self, place: Place, deadline: Option<i64>) {
        if let Some(old) = self.by_task.remove(&place) {
            self.by_time.remove(&(old, place.clone()));
        }
        if let Some(deadline) = deadline {
            self.by_task.insert(place.clone(), deadline);
            self.by_time.insert((deadline, place));
        }
    }

    fn clear_project(&mut self, project: &str) {
        let places: Vec<_> = self
            .by_task
            .keys()
            .filter(|place| place.project == project)
            .cloned()
            .collect();
        for place in places {
            self.set(place, None);
        }
    }

    fn next(&self) -> Option<Duration> {
        let (at, _) = self.by_time.first()?;
        Some(Duration::from_millis(
            at.saturating_sub(progress::now_ms()).max(0) as u64,
        ))
    }

    fn take_due(&mut self, now: i64) -> Vec<Place> {
        let mut due = Vec::new();
        while self.by_time.first().is_some_and(|(at, _)| *at <= now) {
            let (_, place) = self.by_time.pop_first().unwrap();
            self.by_task.remove(&place);
            due.push(place);
        }
        due
    }
}

fn next_deadline(since: i64, now: i64, hours: u32) -> Option<i64> {
    let deadline = since.saturating_add(i64::from(hours) * 3_600_000);
    (hours > 0 && deadline > now).then_some(deadline)
}

#[cfg(test)]
#[derive(Default)]
struct TestReads {
    boards: std::sync::atomic::AtomicUsize,
    tasks: Arc<Mutex<Vec<String>>>,
}

#[derive(Default)]
struct TaskRead {
    view: Option<Value>,
    cards: Vec<crate::native_owner_actions::Open>,
    decisions: Vec<Value>,
    since: Option<i64>,
    working: Option<progress::Working>,
}

fn read_task(
    db: &rusqlite::Transaction<'_>,
    project: &str,
    root: &str,
    task: &str,
    now: i64,
    hours: Option<u32>,
) -> cortex_core::CoreResult<TaskRead> {
    use rusqlite::OptionalExtension;
    let Some(view) = cortex_core::projections::task_records(db, project, root, task)? else {
        return Ok(TaskRead::default());
    };
    let Some(execution) = view.execution_id.as_deref() else {
        return Ok(TaskRead::default());
    };
    let runtime: Option<String> = db
        .query_row(
            "SELECT runtime_task_id FROM workspace_executions WHERE task_id=? AND execution_id=?",
            (task, execution),
            |row| row.get(0),
        )
        .optional()?;
    let Some(runtime) = runtime else {
        return Ok(TaskRead::default());
    };
    let cards = crate::native_owner_actions::task_open_actions(db, task)?;
    let decisions = cortex_core::workspace::control::notification_decisions(
        db,
        root,
        project,
        &crate::actor(),
        execution,
    )?;
    let mut since = None;
    let mut working = None;
    if let Some(hours) = hours.filter(|_| {
        view.checkout_wait_work_continues() != Some(false)
            && !view.warnings.iter().any(|warning| {
                matches!(
                    warning.as_str(),
                    "execution_activity_unconfirmed" | "stale_wait_no_active_work"
                )
            })
            && view
                .runtime_state
                .as_deref()
                .is_some_and(|s| progress::WORKING.contains(&s))
    }) {
        since = progress::deadline_since(db, &runtime)?;
        if let Some(start) = since.filter(|start| stall_elapsed(*start, now, hours).is_some()) {
            let mut spend = progress::read(db, &runtime, now)?;
            spend.stalled_since = since;
            working = Some(progress::Working {
                announced: stall_announced(db, &runtime, start)?,
                task: task.into(),
                runtime,
                spend,
            });
        }
    }
    Ok(TaskRead {
        view: Some(serde_json::to_value(view)?),
        cards,
        decisions,
        since,
        working,
    })
}

fn notify_body(item: &Item, replaces: u32) -> Vec<u8> {
    let channel = workspace_protocol::channel::current();
    let mut body = session_bus::Body::default();
    body.str(&channel.title)
        .u32(replaces)
        .str("dialog-question")
        .str(item.summary())
        .str(&item.body())
        .strings(&["default", "Open"])
        // `sound-name` is a standard freedesktop notification hint.  The native
        // notification server decides whether to play it, so OS notification
        // permissions and quiet/do-not-disturb mode remain authoritative.  It is
        // attached to the one Notify call, never replayed by reconnect resync.
        .string_hints(&[
            ("desktop-entry", &channel.package),
            ("sound-name", "message-new-instant"),
        ])
        .i32(-1);
    body.bytes
}

impl crate::Service {
    /// Connects to the owner's session bus and starts raising notifications. Called once by
    /// the real service; a machine without a session bus stays silent and reports why.
    pub async fn start_notifications(self: &Arc<Self>) {
        self.start_notifications_on(session_bus::session_address())
            .await;
    }

    async fn start_notifications_on(self: &Arc<Self>, address: Option<PathBuf>) {
        let file = self.config.state_dir.join("notifications.json");
        let saved_bytes = std::fs::read(&file).ok();
        let saved: Option<Value> = saved_bytes
            .as_deref()
            .and_then(|b| serde_json::from_slice(b).ok());
        let (signals, mut incoming) = tokio::sync::mpsc::unbounded_channel::<Message>();
        let connected = match address {
            None => Err("no_session_bus"),
            Some(path) => tokio::task::spawn_blocking(move || {
                let bus = Bus::connect(&path, move |m| {
                    let _ = signals.send(m);
                })
                .map_err(|_| "session_bus_unreachable")?;
                // Broadcast forms of the server's signals; GNOME sends them to the sender only.
                let mut rule = session_bus::Body::default();
                rule.str(&format!("type='signal',interface='{NAME}',path='{PATH}'"));
                bus.call(
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "AddMatch",
                    "s",
                    &rule.bytes,
                )
                .map_err(|_| "session_bus_unreachable")?;
                Ok(bus)
            })
            .await
            .unwrap_or(Err("session_bus_unreachable")),
        };
        {
            let mut inner = self
                .notifier
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            inner.state_file = Some(file);
            inner.saved_state = saved_bytes;
            inner.first = saved.is_none();
            if let Some(saved) = &saved {
                inner.enabled = serde_json::from_value(saved["kinds"].clone()).ok();
                inner.stall_hours = saved["stallHours"]
                    .as_u64()
                    .and_then(|h| u32::try_from(h).ok())
                    .filter(|h| STALL_HOURS.contains(h));
                for seen in saved["seen"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    inner.book.see(seen.to_owned());
                }
            }
            if saved.is_some() {
                inner.saved_key = Some((
                    inner.book.seen_revision,
                    Notifier::enabled(&inner),
                    Notifier::stall_hours(&inner),
                ));
            }
            // Without a bus nothing is raised here, but projects are still read for the
            // moments paired phones subscribe to.
            inner.running = true;
            match connected {
                Ok(bus) => {
                    inner.bus = Some(bus);
                    inner.status = "raising";
                }
                Err(code) => {
                    inner.status = code;
                    eprintln!(
                        "{}",
                        json!({"event":"notifications_unavailable","code":code})
                    );
                }
            }
        }
        let service = self.clone();
        tokio::spawn(async move {
            let mut shutdown = service.shutdown.subscribe();
            let mut events = service.events.subscribe();
            service.reconcile_notifications().await;
            let mut settle = None;
            let mut retries = BTreeMap::<String, (tokio::time::Instant, Scope)>::new();
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let next_stall = service
                    .notifier
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .deadlines
                    .next()
                    .map(|delay| tokio::time::Instant::now() + delay);
                let next_retry = retries.values().map(|(at, _)| *at).min();
                tokio::select! {
                    _ = shutdown.changed() => {}
                    event = events.recv() => match event {
                        Ok(event) => if let Some((project, scope)) = changed_scope(&event) {
                            service.notifier.queue(project, scope);
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => service.reconcile_notifications().await,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    Some(message) = incoming.recv() => service.bus_message(message).await,
                    _ = wait_deadline(next_stall) => {
                        let due = service.notifier.inner.lock().unwrap_or_else(|e| e.into_inner())
                            .deadlines.take_due(progress::now_ms());
                        for place in due {
                            service.notifier.queue(&place.project, Scope::Tasks(BTreeSet::from([place.id])));
                        }
                    }
                    _ = wait_deadline(next_retry) => {
                        let now = tokio::time::Instant::now();
                        retries.retain(|project, (at, scope)| {
                            if *at > now { return true; }
                            service.notifier.queue(project, scope.clone());
                            false
                        });
                    }
                    _ = service.notifier.wake.notified() => {
                        settle.get_or_insert_with(|| tokio::time::Instant::now() + SETTLE);
                    }
                    _ = wait_deadline(settle) => {
                        settle = None;
                        let due = std::mem::take(&mut *service.notifier.dirty.lock().unwrap_or_else(|e| e.into_inner()));
                        for (project, mut scope) in due {
                            if let Some((_, retry)) = retries.remove(&project) {
                                scope.merge(retry);
                            }
                            // Preserve the last successful snapshot on read failure and retry.
                            if service.notification_pass(&project, &scope).await.is_err() {
                                retries.insert(project, (tokio::time::Instant::now() + RETRY, scope));
                            }
                        }
                    }
                }
            }
            // The service is stopping: its notifications could no longer be clicked.
            let (bus, ids) = {
                let mut inner = service
                    .notifier
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let ids: Vec<u32> = std::mem::take(&mut inner.book.shown)
                    .into_values()
                    .map(|s| s.id)
                    .collect();
                (inner.bus.take(), ids)
            };
            if let Some(bus) = bus {
                for id in ids {
                    let mut body = session_bus::Body::default();
                    body.u32(id);
                    let _ =
                        bus.notify_only(NAME, PATH, NAME, "CloseNotification", "u", &body.bytes);
                }
            }
        });
    }

    async fn reconcile_notifications(&self) {
        let projects = self
            .state
            .lock()
            .await
            .projects
            .iter()
            .filter(|project| project.activation.is_some())
            .map(|project| project.project_id.clone())
            .collect::<Vec<_>>();
        let mut projects: BTreeSet<_> = projects.into_iter().collect();
        let inner = self
            .notifier
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        projects.extend(inner.product.keys().cloned());
        drop(inner);
        projects.insert(crate::native_mcp_signin::MACHINE.into());
        for project in projects {
            self.notifier.touch(&project);
        }
    }

    async fn notification_pass(&self, project: &str, scope: &Scope) -> io::Result<()> {
        let runtime = self.state.lock().await.native.get(project).cloned();
        let now = progress::now_ms();
        let (hours, targets) = {
            let inner = self
                .notifier
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let targets = match (scope, inner.product.get(project)) {
                (Scope::Tasks(tasks), Some(product)) if runtime.is_some() => Some(
                    tasks
                        .iter()
                        .map(|task| {
                            (
                                task.clone(),
                                (product.task(task), product.places(project, task)),
                            )
                        })
                        .collect::<BTreeMap<_, _>>(),
                ),
                _ => None,
            };
            let hours = Notifier::enabled(&inner)
                .contains(&Kind::Stalled)
                .then(|| Notifier::stall_hours(&inner));
            (hours, targets)
        };
        let product = if targets.is_none() && runtime.is_some() {
            self.prime_notification_stream(project).await?;
            #[cfg(test)]
            self.notifier
                .reads
                .boards
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let call = serde_json::from_value(
                json!({"op":"product.board","projectId":project,"params":{}}),
            )
            .map_err(|_| crate::failure("invalid_request"))?;
            let reply = self.machine(call).await?;
            if reply["ok"] != true {
                return Err(crate::failure("machine_refused"));
            }
            reply["result"].clone()
        } else {
            Value::Null
        };

        let mut found = Vec::new();
        let mut covered = BTreeSet::new();
        let mut deadlines = Vec::new();
        let mut stall_records = Vec::new();
        if let Some(runtime) = &runtime {
            let root = runtime.host.root.to_string_lossy().into_owned();
            let id = project.to_owned();
            let ids = targets
                .as_ref()
                .map(|targets| targets.keys().cloned().collect::<Vec<_>>());
            #[cfg(test)]
            let observer = self.notifier.reads.tasks.clone();
            let read = runtime.host.executor.read_store(move |store| {
                store.read_transaction(|db| {
                let ids = match ids {
                    Some(ids) => ids,
                    None => {
                        let mut statement = db.prepare(
                            "SELECT task_id FROM workspace_tasks
                             WHERE project_id=? AND execution_id IS NOT NULL ORDER BY sequence LIMIT 10001"
                        )?;
                        let ids = statement.query_map([&id], |r| r.get::<_, String>(0))?
                            .collect::<Result<Vec<_>, _>>()?;
                        if ids.len() > 10_000 {
                            return Err(cortex_core::CoreError::Refused("machine_reply_too_large"));
                        }
                        ids
                    }
                };
                ids.into_iter().map(|task| {
                    #[cfg(test)]
                    observer.lock().unwrap_or_else(|e| e.into_inner()).push(task.clone());
                    let snapshot = read_task(db, &id, &root, &task, now, hours)?;
                    Ok((task, snapshot))
                }).collect::<cortex_core::CoreResult<Vec<_>>>()
                })
            }).map_err(|_| crate::failure("storage_unavailable"))?;
            let rows = read
                .await
                .map_err(|_| crate::failure("storage_unavailable"))?
                .map_err(|_| crate::failure("storage_unavailable"))?;
            let mut all_tasks = Vec::new();
            let mut all_cards = Vec::new();
            let mut all_decisions = HashMap::new();
            let mut all_working = Vec::new();
            for (id, task) in rows {
                let place = Place {
                    project: project.into(),
                    sprint: false,
                    id: id.clone(),
                };
                let TaskRead {
                    view,
                    cards,
                    decisions,
                    since,
                    working,
                } = task;
                deadlines.push((
                    place,
                    since
                        .zip(hours)
                        .and_then(|(since, hours)| next_deadline(since, now, hours)),
                ));
                if let Some((product, places)) = targets.as_ref().and_then(|t| t.get(&id)) {
                    covered.extend(places.iter().cloned());
                    let tasks: Vec<_> = view.into_iter().collect();
                    let decisions = HashMap::from([(id, decisions)]);
                    let mut current = items(project, &tasks, product, &decisions, &cards);
                    current.retain(|item| places.contains(&item.place));
                    if let (Some(working), Some(hours)) = (working, hours) {
                        let taken = current.iter().map(|i| i.place.clone()).collect();
                        stall_records.extend(stalls(
                            project,
                            &tasks,
                            product,
                            &[working],
                            &taken,
                            now,
                            hours,
                        ));
                    }
                    found.extend(current);
                } else {
                    all_tasks.extend(view);
                    all_cards.extend(cards);
                    if !decisions.is_empty() {
                        all_decisions.insert(id, decisions);
                    }
                    all_working.extend(working);
                }
            }
            if targets.is_none() {
                found = items(project, &all_tasks, &product, &all_decisions, &all_cards);
                if let Some(hours) = hours {
                    let taken = found.iter().map(|i| i.place.clone()).collect();
                    stall_records.extend(stalls(
                        project,
                        &all_tasks,
                        &product,
                        &all_working,
                        &taken,
                        now,
                        hours,
                    ));
                }
            }
        }
        if project == crate::native_mcp_signin::MACHINE {
            for (id, name, since) in crate::native_mcp_signin::notices() {
                found.push(Item {
                    kind: Kind::Stop,
                    state: format!("mcp:{id}:{since}"),
                    decision: None,
                    detail: Some(format!("Sign in to {name} to let sessions use it.")),
                    place: Place {
                        project: project.into(),
                        sprint: false,
                        id,
                    },
                    label: name,
                });
            }
        }
        let places = targets.is_some().then_some(&covered);
        let mut stall_numbers = HashMap::new();
        let (actions, bus) = {
            let mut inner = self
                .notifier
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if places.is_none() {
                if runtime.is_some() {
                    inner.product.insert(project.into(), Product::new(&product));
                } else {
                    inner.product.remove(project);
                }
                inner.deadlines.clear_project(project);
            }
            for (place, deadline) in deadlines {
                inner.deadlines.set(place, deadline);
            }
            for stalled in stall_records {
                let key = stalled.item.fingerprint();
                if stalled.announced {
                    inner.book.see(key.clone());
                }
                stall_numbers.insert(key, (stalled.runtime, stalled.since, stalled.numbers));
                found.push(stalled.item);
            }
            // Paired phones read every moment, whatever a desktop window shows or wants.
            self.notifier
                .publish_moments(&mut inner, project, places, &found);
            if inner.bus.is_none() {
                // Nothing is raised, so nothing is marked as announced either.
                return Ok(());
            }
            let now = Instant::now();
            let focus = inner
                .focus
                .as_ref()
                .filter(|(_, until)| *until > now)
                .map(|(p, _)| p.clone());
            let enabled = Notifier::enabled(&inner);
            // The notifier can start before an approved project's runtime opens.
            let machine = project == crate::native_mcp_signin::MACHINE;
            let prime = inner.first
                && (runtime.is_some() || machine)
                && inner.primed.insert(project.to_owned());
            let save = runtime.is_some() || machine && !found.is_empty();
            let actions =
                inner
                    .book
                    .plan_scope(project, places, found, focus.as_ref(), &enabled, prime);
            if save {
                Notifier::save(&mut inner);
            }
            (actions, inner.bus.clone())
        };
        let Some(bus) = bus else { return Ok(()) };
        for action in actions {
            let bus = bus.clone();
            match action {
                Action::Withdraw { id } => {
                    let mut body = session_bus::Body::default();
                    body.u32(id);
                    let _ =
                        bus.notify_only(NAME, PATH, NAME, "CloseNotification", "u", &body.bytes);
                }
                Action::Raise { item, replaces } => {
                    let body = notify_body(&item, replaces);
                    let reply = tokio::task::spawn_blocking(move || {
                        bus.call(NAME, PATH, NAME, "Notify", "susssasa{sv}i", &body)
                    })
                    .await;
                    let reply = match reply {
                        Ok(Ok(reply)) => reply,
                        _ => {
                            let mut inner = self
                                .notifier
                                .inner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            inner.book.unsee(&item.fingerprint());
                            return Err(io::Error::other("notification_not_delivered"));
                        }
                    };
                    let Some(id) = reply.body.first().and_then(Arg::u32) else {
                        let mut inner = self
                            .notifier
                            .inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        inner.book.unsee(&item.fingerprint());
                        return Err(io::Error::other("notification_not_delivered"));
                    };
                    {
                        let mut inner = self
                            .notifier
                            .inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        inner.server = Some(reply.sender);
                        inner.book.raised(&item, id);
                    }
                    if let (Some((task, since, numbers)), Some(runtime)) =
                        (stall_numbers.remove(&item.fingerprint()), &runtime)
                    {
                        if let Ok(write) = runtime.host.executor.write(move |db| {
                            record_stall_tx(db, &task, since, numbers)?;
                            Ok(())
                        }) {
                            let _ = write.await;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn bus_message(self: &Arc<Self>, m: Message) {
        if m.kind != 4 || m.interface != NAME || m.path != PATH {
            return;
        }
        let first = m.body.first().and_then(Arg::u32);
        let text = m.body.get(1).and_then(Arg::str).unwrap_or("").to_owned();
        let click = {
            let mut inner = self
                .notifier
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // Only the server that took this service's notifications speaks for them.
            if inner.server.as_deref().is_some_and(|s| s != m.sender) {
                return;
            }
            let Some(id) = first else { return };
            match m.member.as_str() {
                "ActivationToken" => {
                    inner.book.token(id, &text);
                    None
                }
                "NotificationClosed" => {
                    inner.book.closed(id);
                    None
                }
                "ActionInvoked" => inner.book.invoked(id, &text).map(|(target, token)| {
                    let nonce = inner.handoff.clicked(target.clone(), token, Instant::now());
                    (nonce, target)
                }),
                _ => None,
            }
        };
        let Some((nonce, target)) = click else { return };
        let _ = self
            .events
            .send(json!({"type":"notification_open","nonce":nonce,"target":target}));
        let service = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CLAIM).await;
            let token = service
                .notifier
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .handoff
                .unclaimed(&nonce, Instant::now());
            if let Some(token) = token {
                let argv = launch_command(token.as_deref());
                let started = tokio::process::Command::new(&argv[0])
                    .args(&argv[1..])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await;
                if !started.is_ok_and(|s| s.success()) {
                    eprintln!("{}", json!({"event":"notification_launch_failed"}));
                }
            }
        });
    }

    /// `notifications.subscribe`: the current moments snapshot at once, then a new one after
    /// every change, as `notification_moments` service events. A frame from the caller, its
    /// close or the service stopping ends it.
    pub(crate) async fn serve_moments(
        &self,
        mut reader: tokio::net::unix::OwnedReadHalf,
        mut writer: tokio::net::unix::OwnedWriteHalf,
        mut moments: tokio::sync::watch::Receiver<Value>,
    ) -> io::Result<()> {
        let mut shutdown = self.shutdown.subscribe();
        let frame = crate::read_frame(&mut reader);
        tokio::pin!(frame);
        loop {
            let mut event = {
                let current = moments.borrow_and_update();
                if current.is_object() {
                    current.clone()
                } else {
                    json!({"moments": []})
                }
            };
            event["type"] = json!("notification_moments");
            tokio::time::timeout(
                self.config.request_timeout,
                crate::write_frame(
                    &mut writer,
                    &json!({"jsonrpc":"2.0","method":"service.event","params":event}),
                ),
            )
            .await
            .map_err(|_| crate::failure("client_write_timeout"))??;
            tokio::select! {
                changed = moments.changed() => if changed.is_err() { return Ok(()) },
                _ = &mut frame => return Ok(()),
                _ = shutdown.changed() => return Ok(()),
            }
        }
    }

    /// `notifications.report`, `notifications.opened` and `notifications.take`.
    pub(crate) async fn notifications_call(
        &self,
        method: &str,
        params: Value,
    ) -> io::Result<Value> {
        let raising = self.notifier.raising();
        if method == "notifications.report" {
            let (place, kinds, stall) = report_with_threshold(params)?;
            let (focus, changed) = {
                let mut inner = self
                    .notifier
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                let before = inner
                    .focus
                    .as_ref()
                    .filter(|(_, until)| *until > now)
                    .map(|(place, _)| place.clone());
                let after = place.clone();
                inner.focus = place.map(|p| (p, now + FOCUS_TTL));
                let changed = Notifier::enabled(&inner) != kinds
                    || stall.is_some_and(|h| Notifier::stall_hours(&inner) != h);
                if changed {
                    inner.enabled = Some(kinds);
                    if stall.is_some() {
                        inner.stall_hours = stall;
                    }
                    Notifier::save(&mut inner);
                }
                (if before != after { after } else { None }, changed)
            };
            // A new focus may withdraw its own notification. Preference changes
            // also refresh existing moments and all working deadlines.
            if changed {
                self.reconcile_notifications().await;
            } else if let Some(place) = focus {
                if place.sprint {
                    self.notifier.touch(&place.project);
                } else {
                    self.notifier
                        .queue(&place.project, Scope::Tasks(BTreeSet::from([place.id])));
                }
            }
            return Ok(json!({"raising":raising}));
        }
        let mut inner = self
            .notifier
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match method {
            "notifications.opened" => {
                let nonce = params
                    .get("nonce")
                    .and_then(Value::as_str)
                    .filter(|n| id_ok(n) && params.as_object().is_some_and(|m| m.len() == 1))
                    .ok_or_else(|| crate::failure("invalid_params"))?;
                Ok(match inner.handoff.opened(nonce) {
                    Some(token) => json!({"claimed":true,"token":token}),
                    None => json!({"claimed":false,"token":null}),
                })
            }
            "notifications.take" if params == json!({}) => {
                Ok(json!({"target":inner.handoff.take(Instant::now())}))
            }
            _ => Err(crate::failure("invalid_params")),
        }
    }
}

#[cfg(test)]
#[path = "notifier_tests.rs"]
mod tests;
