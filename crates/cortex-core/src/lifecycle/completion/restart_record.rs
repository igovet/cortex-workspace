//! Typed restart failure records.
//!
//! A restart record is a line a worker-question restart journey prints where it stalls
//! (`restart-failure: <kind> <key>=<value> ...`). The text of a line is never trusted:
//! each line is parsed by record kind into a typed value (numbers are integers, every
//! label comes from a closed set and is represented by a `&'static str` of this
//! module), and what is retained is the canonical serialization of that value. A line
//! that does not parse is dropped, so no input character reaches the retained record
//! except through an integer or a label this module itself spells. A field that would
//! carry free text (a process name, a reason, a state) is mapped to a closed label, or
//! to `other`/`unclassified` when the input is not one of them; the input is not copied.

use super::{RESTART_RECORD_MAX_BYTES, RESTART_RECORD_MAX_FIELDS, RESTART_RECORD_PREFIX};
use std::fmt::Write;

/// Who wrote the line being parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartRecordSource {
    /// A test's own output (any pipe): only the kinds a producer emits.
    Producer,
    /// The verifier capture's retained text: also the capture's own `capture_overflow`.
    Capture,
    /// Format validation only: every kind, including the two the runtime writes.
    Any,
}

const PRODUCER_KINDS: [&str; 9] = [
    "deadline",
    "summary",
    "fence",
    "look",
    "no_decision",
    "log_unreadable",
    "holder",
    "overflow",
    "snapshot",
];

const WHAT_STEMS: &[&str] = &[
    "answered_delivery",
    "restart_signal",
    "restart_signal_deadline",
    "service_unreachable_after_restart",
    "project_activation_after_restart",
    "owned_blocker_not_named",
    // The release of the one owned blocker that was not confirmed: the child could not be
    // collected in time, collecting it failed, there was no child to collect, or it was
    // collected and its exact identity did not then read departed.
    "owned_blocker_release_unreaped",
    "owned_blocker_release_reap_failed",
    "owned_blocker_release_no_child",
    "owned_blocker_release_not_departed",
    "held_peer_exit_after_gate_removed",
    "held_peer_not_named",
    "registry_boundary_violated",
    "restart_journey_timeout",
    "restart_journey",
    "decisions_list",
    "decisions_answer",
    "decisions_retry",
    "stale_version_retry",
    "answer_exit",
    "service_exit",
    "journey",
    "recovery",
    "delivery",
];
const STATE_LABELS: &[&str] = &[
    "none",
    "delivered",
    "owned_blocker_alive",
    "held_old_peer_alive",
    "no_store_on_this_path",
    "task_state_unreadable",
    "unreadable",
    "unknown",
];
const TASK_STATES: &[&str] = &[
    "CREATED",
    "PLANNING",
    "PLAN_READY",
    "EXECUTING",
    "REVIEWING",
    "VERIFYING",
    "ANSWER_READY",
    "WAITING_USER",
    "RECOVERING",
    "PAUSED",
    "FAILED",
    "CANCELLED",
    "COMPLETED",
];
const BLOCKERS: &[&str] = &["native_session_outcome_unknown", "owner_stopped"];
const VIEWS: &[&str] = &["registry", "system"];
const DECISION_KINDS: &[&str] = &["startup", "recheck"];
const DECISION_OUTCOMES: &[&str] = &["clear", "fenced", "unreadable"];
const SUMMARY_COUNTS: &[&str] = &[
    "decisions",
    "startup_clear",
    "startup_fenced",
    "startup_unreadable",
    "recheck_clear",
    "recheck_fenced",
    "recheck_unreadable",
];
const COMMS: &[&str] = &[
    "codex-acp",
    "codex",
    "claude",
    "claude-code-acp",
    "cortex-acp",
    "cortex-workspac",
    "workspace-servi",
    "cortex-mcp-rela",
    "fake-engine",
    "sh",
    "bash",
    "dash",
    "node",
    "cargo",
    "rustc",
    "git",
    "sleep",
    "cat",
    "tail",
    "env",
    "timeout",
    "python3",
    "nc",
    "socat",
    "tokio-runtime-w",
    "cargo-test",
];
const WHYS: &[&str] = &[
    "cwd_in_project",
    "cwd_unreadable",
    "stat_unreadable",
    "stat_unparseable",
    "pid_reused",
    "departed",
    "unobserved",
];
const NOWS: &[&str] = &["alive", "departed", "unknown"];
/// The verdicts a wait's final look at one peer may carry: the presence and the reason the
/// classifier gave for it. Only these pairs are well-formed; any other combination (an
/// `alive` that is not a `match`, a `departed` with an unreadable stat, ...) is not a
/// look and is dropped, never relabelled.
const LOOK_VERDICTS: &[(&str, &str)] = &[
    ("alive", "match"),
    ("departed", "no_process"),
    ("departed", "zombie"),
    ("departed", "start_mismatch"),
    ("unknown", "stat_unreadable"),
    ("unknown", "stat_unparseable"),
    ("unknown", "registered_unparseable"),
    ("unknown", "pid_mismatch"),
];
const WHOS: &[&str] = &[
    "owned_blocker",
    "registered_peer",
    "unregistered",
    "unknown",
];
const SNAPSHOT_REASONS: &[&str] = &[
    "project_peer_visible",
    "none_visible",
    "unobservable_no_fixture",
];

fn closed(value: &str, set: &[&'static str]) -> Option<&'static str> {
    set.iter().copied().find(|s| *s == value)
}
fn label(value: &str, set: &[&'static str], fallback: &'static str) -> &'static str {
    closed(value, set).unwrap_or(fallback)
}
/// A decimal integer: 1 to 20 digits that fit a `u64`.
fn count(value: &str) -> Option<u64> {
    (!value.is_empty() && value.len() <= 20 && value.bytes().all(|b| b.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Suffix {
    None,
    /// `_after_<n>s`
    After(u64),
    /// `_<n>s`
    Secs(u64),
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct What {
    stem: &'static str,
    suffix: Suffix,
}
impl What {
    fn parse(value: &str) -> What {
        let (stem, suffix) = match value.rsplit_once('_') {
            Some((head, tail)) => match tail.strip_suffix('s').and_then(count) {
                Some(n) => match head.strip_suffix("_after") {
                    Some(stem) => (stem, Suffix::After(n)),
                    None => (head, Suffix::Secs(n)),
                },
                None => (value, Suffix::None),
            },
            None => (value, Suffix::None),
        };
        What {
            stem: label(stem, &WHAT_STEMS, "unclassified"),
            suffix,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Label(&'static str),
    Task {
        prefixed: bool,
        state: &'static str,
        blocker: Option<&'static str>,
    },
}
impl State {
    fn parse(value: &str) -> State {
        if let Some(l) = closed(value, &STATE_LABELS) {
            return State::Label(l);
        }
        let (prefixed, rest) = match value.strip_prefix("task_") {
            Some(rest) => (true, rest),
            None => (false, value),
        };
        for &state in TASK_STATES {
            let Some(tail) = rest.strip_prefix(state) else {
                continue;
            };
            let blocker = match tail.strip_prefix('_') {
                _ if tail.is_empty() => None,
                Some("") => None,
                Some(b) => Some(label(b, &BLOCKERS, "other")),
                None => continue,
            };
            return State::Task {
                prefixed,
                state,
                blocker,
            };
        }
        State::Label("unclassified")
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
enum Settled {
    Count(u64),
    Unreadable,
}
#[derive(Debug, Clone, PartialEq, Eq)]
enum Start {
    Number(u64),
    Unobserved,
}
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unreadable {
    Errno(u64),
    Label(&'static str),
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct Last {
    kind: &'static str,
    outcome: &'static str,
    at: u64,
}
/// The start identity a peer was registered with, or that it is not a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Registered {
    Number(u64),
    Unknown,
}
/// The latest recorded fencing decision, or that none was logged.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fence {
    None,
    Fenced {
        last: Last,
        /// Holders the decision's own record named (its recorded list).
        named: u64,
        /// Holders it counted without naming them.
        more: u64,
        /// Decisions logged after it (a later clear or unreadable decision).
        after: u64,
    },
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct Summary {
    view: Vec<&'static str>,
    counts: Vec<(&'static str, u64)>,
    settled: Option<Settled>,
    last: Option<Last>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct Holder {
    pid: u64,
    start: Start,
    registered: Option<u64>,
    comm: Option<&'static str>,
    why: Option<&'static str>,
    errno: Option<u32>,
    /// Bit `kind * 3 + outcome` of the decisions that named this holder.
    seen: u8,
    now: Option<&'static str>,
    who: Option<&'static str>,
    /// Named by the latest recorded fencing decision itself.
    latest: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    at: Option<&'static str>,
    opaque: Option<u64>,
    pid: Option<u64>,
    who: Option<&'static str>,
    reason: Option<&'static str>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
enum Record {
    Deadline {
        what: What,
        state: Option<State>,
    },
    Summary(Summary),
    NoDecision {
        reason: &'static str,
        settled: Option<Settled>,
    },
    LogUnreadable {
        reason: Unreadable,
        settled: Option<Settled>,
    },
    Holder(Holder),
    /// Which holders the latest recorded fencing decision named, kept apart from what any
    /// wait observed.
    Fence(Fence),
    /// A wait's final look at one owned peer: its exact identity (pid and registered start)
    /// with the verdict and reason of the poll that failed.
    Look {
        pid: u32,
        registered: Registered,
        now: &'static str,
        why: &'static str,
    },
    Overflow {
        listed: Option<u64>,
        not_listed: Option<u64>,
        not_named: Option<u64>,
        not_looked: Option<u64>,
    },
    Snapshot(Snapshot),
    /// `capture_overflow` or `excerpt_overflow`.
    Loss {
        kind: &'static str,
        dropped: u64,
        rejected: u64,
    },
}

/// The key/value tokens of one record.
struct Fields<'a>(Vec<(&'a str, &'a str)>);
impl<'a> Fields<'a> {
    fn take(&mut self, key: &str) -> Option<&'a str> {
        let at = self.0.iter().position(|(k, _)| *k == key)?;
        Some(self.0.remove(at).1)
    }
    fn number(&mut self, key: &str) -> Result<Option<u64>, ()> {
        match self.take(key) {
            None => Ok(None),
            Some(v) => count(v).map(Some).ok_or(()),
        }
    }
    fn settled(&mut self) -> Result<Option<Settled>, ()> {
        match self.take("settled_events") {
            None => Ok(None),
            Some("unreadable") => Ok(Some(Settled::Unreadable)),
            Some(v) => count(v).map(|n| Some(Settled::Count(n))).ok_or(()),
        }
    }
    /// Whether every token was consumed (a leftover key is unknown for this kind).
    fn done(&self) -> bool {
        self.0.is_empty()
    }
}

fn parse_record(line: &str, source: RestartRecordSource) -> Option<Record> {
    if line.len() > RESTART_RECORD_MAX_BYTES || !line.is_ascii() {
        return None;
    }
    let rest = line.strip_prefix(RESTART_RECORD_PREFIX)?;
    let mut tokens = rest.split(' ');
    let kind = tokens.next()?;
    let allowed = match source {
        RestartRecordSource::Producer => PRODUCER_KINDS.contains(&kind),
        RestartRecordSource::Capture => {
            PRODUCER_KINDS.contains(&kind) || kind == "capture_overflow"
        }
        RestartRecordSource::Any => {
            PRODUCER_KINDS.contains(&kind)
                || kind == "capture_overflow"
                || kind == "excerpt_overflow"
        }
    };
    if !allowed {
        return None;
    }
    let mut fields = Fields(Vec::new());
    for token in tokens {
        let (key, value) = token.split_once('=')?;
        if fields.0.len() == RESTART_RECORD_MAX_FIELDS
            || fields.0.iter().any(|(k, _)| *k == key)
            || key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            || value.is_empty()
            || value.len() > 48
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:@+-".contains(&b))
        {
            return None;
        }
        fields.0.push((key, value));
    }
    parse_kind(kind, fields).ok().flatten()
}

fn parse_kind(kind: &str, mut f: Fields<'_>) -> Result<Option<Record>, ()> {
    let record = match kind {
        "deadline" => Record::Deadline {
            what: What::parse(f.take("what").ok_or(())?),
            state: f.take("state").map(State::parse),
        },
        "fence" => match f.take("state").ok_or(())? {
            "none" => Record::Fence(Fence::None),
            "fenced" => {
                let last = parse_last(f.take("last").ok_or(())?)?;
                if last.outcome != "fenced" {
                    return Err(());
                }
                Record::Fence(Fence::Fenced {
                    last,
                    named: f.number("named")?.ok_or(())?,
                    more: f.number("more")?.ok_or(())?,
                    after: f.number("after")?.ok_or(())?,
                })
            }
            _ => return Err(()),
        },
        "look" => {
            let pid = u32::try_from(f.number("pid")?.ok_or(())?)
                .ok()
                .filter(|pid| *pid != 0)
                .ok_or(())?;
            let registered = match f.take("registered").ok_or(())? {
                "unknown" => Registered::Unknown,
                v => Registered::Number(count(v).ok_or(())?),
            };
            let now = f.take("now").ok_or(())?;
            let why = f.take("why").ok_or(())?;
            let (now, why) = LOOK_VERDICTS
                .iter()
                .copied()
                .find(|(n, w)| *n == now && *w == why)
                .ok_or(())?;
            Record::Look {
                pid,
                registered,
                now,
                why,
            }
        }
        "summary" => {
            let view = f.take("view").ok_or(())?;
            let mut views: Vec<&'static str> =
                view.split('+').map(|v| label(v, &VIEWS, "other")).collect();
            views.sort_by_key(|v| VIEWS.iter().position(|x| x == v).unwrap_or(VIEWS.len()));
            views.dedup();
            let mut counts = Vec::new();
            for &key in SUMMARY_COUNTS {
                if let Some(n) = f.number(key)? {
                    counts.push((key, n));
                }
            }
            let settled = f.settled()?;
            let last = match f.take("last") {
                None => None,
                Some(v) => Some(parse_last(v)?),
            };
            Record::Summary(Summary {
                view: views,
                counts,
                settled,
                last,
            })
        }
        "no_decision" => Record::NoDecision {
            reason: label(f.take("reason").ok_or(())?, &["none_logged"], "other"),
            settled: f.settled()?,
        },
        "log_unreadable" => {
            let reason = f.take("reason").ok_or(())?;
            let reason = match reason.strip_prefix("errno_").and_then(count) {
                Some(n) => Unreadable::Errno(n),
                None => Unreadable::Label(label(reason, &["no_fixture", "unreadable"], "other")),
            };
            Record::LogUnreadable {
                reason,
                settled: f.settled()?,
            }
        }
        "holder" => {
            let pid = f.number("pid")?.ok_or(())?;
            let start = match f.take("start").ok_or(())? {
                "unobserved" => Start::Unobserved,
                v => Start::Number(count(v).ok_or(())?),
            };
            let registered = f.number("registered")?;
            let comm = match f.take("comm") {
                None => None,
                Some(v) if v.len() > 15 => return Err(()),
                Some(v) => Some(label(v, &COMMS, "other")),
            };
            let why = f.take("why").map(|v| label(v, &WHYS, "other"));
            let errno = match f.take("errno") {
                None => None,
                Some(v) => Some(u32::try_from(count(v).ok_or(())?).map_err(|_| ())?),
            };
            let mut seen = 0u8;
            if let Some(v) = f.take("seen") {
                for tag in v.split('+') {
                    if let Some(bit) = SUMMARY_COUNTS[1..].iter().position(|t| *t == tag) {
                        seen |= 1 << bit;
                    }
                }
            }
            let now = f.take("now").map(|v| label(v, &NOWS, "unknown"));
            let who = f.take("who").map(|v| label(v, &WHOS, "unknown"));
            // Membership is a fact or absent: any other spelling is not a holder record.
            let latest = match f.take("latest") {
                None => false,
                Some("yes") => true,
                Some(_) => return Err(()),
            };
            Record::Holder(Holder {
                pid,
                start,
                registered,
                comm,
                why,
                errno,
                seen,
                now,
                who,
                latest,
            })
        }
        "overflow" => Record::Overflow {
            listed: f.number("listed")?,
            not_listed: f.number("not_listed")?,
            not_named: f.number("not_named")?,
            not_looked: f.number("not_looked")?,
        },
        "snapshot" => Record::Snapshot(Snapshot {
            at: f
                .take("at")
                .map(|v| label(v, &["deadline", "decision"], "other")),
            opaque: f.number("opaque")?,
            pid: f.number("pid")?,
            who: f.take("who").map(|v| label(v, &WHOS, "unknown")),
            // An observation failure names its error kind; only the fact that it failed is kept.
            reason: f.take("reason").map(|v| {
                if v.starts_with("unobservable_") && v != "unobservable_no_fixture" {
                    "unobservable_other"
                } else {
                    // A candidate a decision could not identify keeps its reason label.
                    closed(v, SNAPSHOT_REASONS)
                        .or_else(|| closed(v, WHYS))
                        .unwrap_or("other")
                }
            }),
        }),
        "capture_overflow" | "excerpt_overflow" => Record::Loss {
            kind: if kind == "capture_overflow" {
                "capture_overflow"
            } else {
                "excerpt_overflow"
            },
            dropped: f.number("dropped")?.ok_or(())?,
            rejected: f.number("rejected")?.ok_or(())?,
        },
        _ => return Ok(None),
    };
    Ok(f.done().then_some(record))
}

/// `<kind>:<outcome>@<at>` of one decision, from the closed kinds and outcomes.
fn parse_last(v: &str) -> Result<Last, ()> {
    let (kind, rest) = v.split_once(':').ok_or(())?;
    let (outcome, at) = rest.split_once('@').ok_or(())?;
    Ok(Last {
        kind: closed(kind, &DECISION_KINDS).ok_or(())?,
        outcome: closed(outcome, &DECISION_OUTCOMES).ok_or(())?,
        at: count(at).ok_or(())?,
    })
}

fn put(out: &mut String, key: &str, value: impl std::fmt::Display) {
    let _ = write!(out, " {key}={value}");
}

impl Record {
    fn render(&self) -> String {
        let mut out = String::from(RESTART_RECORD_PREFIX);
        match self {
            Record::Deadline { what, state } => {
                out.push_str("deadline");
                let mut v = String::from(what.stem);
                match what.suffix {
                    Suffix::None => {}
                    Suffix::After(n) => {
                        let _ = write!(v, "_after_{n}s");
                    }
                    Suffix::Secs(n) => {
                        let _ = write!(v, "_{n}s");
                    }
                }
                put(&mut out, "what", v);
                match state {
                    None => {}
                    Some(State::Label(l)) => put(&mut out, "state", l),
                    Some(State::Task {
                        prefixed,
                        state,
                        blocker,
                    }) => {
                        let mut v = String::new();
                        if *prefixed {
                            v.push_str("task_");
                        }
                        v.push_str(state);
                        if let Some(b) = blocker {
                            v.push('_');
                            v.push_str(b);
                        }
                        put(&mut out, "state", v);
                    }
                }
            }
            Record::Summary(s) => {
                out.push_str("summary");
                put(&mut out, "view", s.view.join("+"));
                for (key, n) in &s.counts {
                    put(&mut out, key, n);
                }
                render_settled(&mut out, &s.settled);
                if let Some(last) = &s.last {
                    put(
                        &mut out,
                        "last",
                        format!("{}:{}@{}", last.kind, last.outcome, last.at),
                    );
                }
            }
            Record::NoDecision { reason, settled } => {
                out.push_str("no_decision");
                put(&mut out, "reason", reason);
                render_settled(&mut out, settled);
            }
            Record::LogUnreadable { reason, settled } => {
                out.push_str("log_unreadable");
                match reason {
                    Unreadable::Errno(n) => put(&mut out, "reason", format!("errno_{n}")),
                    Unreadable::Label(l) => put(&mut out, "reason", l),
                }
                render_settled(&mut out, settled);
            }
            Record::Holder(h) => {
                out.push_str("holder");
                put(&mut out, "pid", h.pid);
                match h.start {
                    Start::Number(n) => put(&mut out, "start", n),
                    Start::Unobserved => put(&mut out, "start", "unobserved"),
                }
                if let Some(n) = h.registered {
                    put(&mut out, "registered", n);
                }
                if let Some(v) = h.comm {
                    put(&mut out, "comm", v);
                }
                if let Some(v) = h.why {
                    put(&mut out, "why", v);
                }
                if let Some(n) = h.errno {
                    put(&mut out, "errno", n);
                }
                if h.seen != 0 {
                    let tags: Vec<&str> = SUMMARY_COUNTS[1..]
                        .iter()
                        .enumerate()
                        .filter(|(bit, _)| h.seen & (1 << bit) != 0)
                        .map(|(_, tag)| *tag)
                        .collect();
                    put(&mut out, "seen", tags.join("+"));
                }
                if let Some(v) = h.now {
                    put(&mut out, "now", v);
                }
                if let Some(v) = h.who {
                    put(&mut out, "who", v);
                }
                if h.latest {
                    put(&mut out, "latest", "yes");
                }
            }
            Record::Fence(Fence::None) => out.push_str("fence state=none"),
            Record::Fence(Fence::Fenced {
                last,
                named,
                more,
                after,
            }) => {
                out.push_str("fence");
                put(&mut out, "state", "fenced");
                put(
                    &mut out,
                    "last",
                    format!("{}:{}@{}", last.kind, last.outcome, last.at),
                );
                put(&mut out, "named", named);
                put(&mut out, "more", more);
                put(&mut out, "after", after);
            }
            Record::Look {
                pid,
                registered,
                now,
                why,
            } => {
                out.push_str("look");
                put(&mut out, "pid", pid);
                match registered {
                    Registered::Number(n) => put(&mut out, "registered", n),
                    Registered::Unknown => put(&mut out, "registered", "unknown"),
                }
                put(&mut out, "now", now);
                put(&mut out, "why", why);
            }
            Record::Overflow {
                listed,
                not_listed,
                not_named,
                not_looked,
            } => {
                out.push_str("overflow");
                for (key, n) in [
                    ("listed", listed),
                    ("not_listed", not_listed),
                    ("not_named", not_named),
                    ("not_looked", not_looked),
                ] {
                    if let Some(n) = n {
                        put(&mut out, key, n);
                    }
                }
            }
            Record::Snapshot(s) => {
                out.push_str("snapshot");
                if let Some(v) = s.at {
                    put(&mut out, "at", v);
                }
                if let Some(n) = s.opaque {
                    put(&mut out, "opaque", n);
                }
                if let Some(n) = s.pid {
                    put(&mut out, "pid", n);
                }
                if let Some(v) = s.who {
                    put(&mut out, "who", v);
                }
                if let Some(v) = s.reason {
                    put(&mut out, "reason", v);
                }
            }
            Record::Loss {
                kind,
                dropped,
                rejected,
            } => {
                out.push_str(kind);
                put(&mut out, "dropped", dropped);
                put(&mut out, "rejected", rejected);
            }
        }
        out
    }
}

fn render_settled(out: &mut String, settled: &Option<Settled>) {
    match settled {
        None => {}
        Some(Settled::Count(n)) => put(out, "settled_events", n),
        Some(Settled::Unreadable) => put(out, "settled_events", "unreadable"),
    }
}

/// The canonical form of a restart failure record written by `source`, or `None` when
/// the line is not a well-formed record of a kind that source may write. The result is
/// built from typed values and closed labels only, never from the input text.
pub fn canonical_restart_record(line: &str, source: RestartRecordSource) -> Option<String> {
    parse_record(line, source).map(|r| r.render())
}

impl Record {
    /// How much a record matters when the bounded capture or excerpt cannot keep all of
    /// them; lower is kept first. The decision-bound evidence (the stalled deadline, the
    /// decision summary, the latest fence's membership and a wait's saved final looks)
    /// comes first, then the holders the latest fencing decision itself named, then the
    /// holders of earlier decisions, and last the overflow counts and the deadline
    /// snapshot, which describe what was seen rather than what decided.
    fn rank(&self) -> u8 {
        match self {
            Record::Holder(h) if h.latest => 1,
            Record::Holder(_) => 2,
            Record::Overflow { .. } | Record::Snapshot(_) => 3,
            _ => 0,
        }
    }
}

/// The priority rank of a well-formed record line (see [`Record::rank`]); a line that is
/// not a record ranks last.
pub fn restart_record_rank(line: &str) -> u8 {
    parse_record(line, RestartRecordSource::Any).map_or(u8::MAX, |r| r.rank())
}

/// What admitting one canonical record into a bounded set did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartAdmission {
    /// The exact record is already kept; nothing changes and nothing is lost.
    Duplicate,
    /// Kept, with room to spare.
    Kept,
    /// Kept in place of a lower-priority record that is now lost (counted as dropped).
    Displaced,
    /// Not kept: the set is full of records at least as important (counted as dropped).
    Dropped,
}

/// Admits `record` into `kept` (canonical lines in arrival order, at most `max`), with
/// `ranks` parallel to it. When the set is full a record displaces the least important
/// kept one (the latest of the lowest priority) only if it is strictly more important; so
/// a flood of incidental or historical records can never push the decision-bound ones out,
/// and records of one priority keep the first ones that arrived.
pub fn admit_restart_record(
    kept: &mut Vec<String>,
    ranks: &mut Vec<u8>,
    record: String,
    max: usize,
) -> RestartAdmission {
    if kept.contains(&record) {
        return RestartAdmission::Duplicate;
    }
    let rank = restart_record_rank(&record);
    if kept.len() < max {
        kept.push(record);
        ranks.push(rank);
        return RestartAdmission::Kept;
    }
    let worst = ranks.iter().enumerate().map(|(i, r)| (*r, i)).max();
    match worst {
        Some((worst_rank, at)) if rank < worst_rank => {
            kept.remove(at);
            ranks.remove(at);
            kept.push(record);
            ranks.push(rank);
            RestartAdmission::Displaced
        }
        _ => RestartAdmission::Dropped,
    }
}
