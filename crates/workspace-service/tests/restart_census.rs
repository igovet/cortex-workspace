//! The failure records of a stalled worker-question restart journey.
//!
//! `native_desktop` includes this file (`#[path]`) to describe what held a restart:
//! every recovery decision its service logged (`workspace-service: recovery
//! decision=...`, written by the decision itself), the processes that decision named
//! (pid with start identity, kernel name, reason, errno), whether each is still there
//! and who owns it, and, separately labelled, a snapshot taken at the deadline.
//!
//! The text is the restart failure record format the runtime keeps from a failed
//! verification (`cortex_core::lifecycle::completion::restart_failure_record`): one
//! `restart-failure: <kind> <key>=<value> ...` line per fact, most useful first, at most
//! twelve of them, every value from a closed alphabet. The verifier capture keeps those
//! lines from the full output stream and `failure_excerpt` lists them right after the
//! cargo stage record, so neither earlier noise nor a saturated raw prefix can hide
//! them. No command line, environment or path is ever part of one: a value is built
//! only from the service's own bounded decision lines and the test's own identities.
//! The tests below run the real capture consumer's validator and the real excerpt over
//! what is rendered here.

#![allow(dead_code)]

use cortex_core::lifecycle::completion::{
    restart_failure_record, MAX_RESTART_RECORDS, RESTART_RECORD_PREFIX,
};
use std::collections::BTreeMap;

/// Most distinct holders the records list; the rest are counted. The 12-record budget is
/// shared (see [`render`]), so fewer are listed when decision-bound evidence needs the room.
pub const HOLDERS_SHOWN: usize = 5;
/// Most peers of the deadline snapshot the records list, in whatever room is left.
pub const SNAPSHOT_PEERS: usize = 3;
/// Most owned peers whose final look the records list; the rest are counted.
pub const LOOKS_SHOWN: usize = 3;

/// What one owned peer showed at the last poll of a wait, as that poll saw it: the exact
/// numeric pid and the start identity the registry holds for it, with the classifier's
/// verdict and reason. It is the wait's own observation, never a later sample, and says
/// nothing about whether the peer was named by a recovery decision.
#[derive(Clone, Debug)]
pub struct PeerLook {
    pub pid: u32,
    /// The registered start identity, as text (not necessarily a number).
    pub start: String,
    pub presence: Presence,
    pub why: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Holder {
    pub pid: String,
    pub start: String,
    pub comm: String,
    pub why: String,
    pub errno: String,
    /// The identity a peer registry expected for this pid, when the decision's scan took
    /// the candidate from one. `start` is what that scan itself read of the pid (or
    /// `unobserved`); neither is ever read again after the decision.
    pub registered: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// `startup` or `recheck`.
    pub kind: String,
    /// `clear`, `fenced` or `unreadable`.
    pub outcome: String,
    pub at: String,
    /// How the scan found its candidates: `registry` or `system`.
    pub view: String,
    pub total: usize,
    /// Holders the decision counted but did not name.
    pub more: usize,
    pub holders: Vec<Holder>,
}

/// What the test knows of one named holder now: whether that exact process (pid with
/// start identity) is still there, and whose it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Standing {
    /// `alive`, `departed` or `unknown`.
    pub now: &'static str,
    /// `owned_blocker` (the one process a case holds on purpose), `registered_peer`
    /// (a registered peer of the journey), `unregistered` (alive but in no registry:
    /// the boundary was violated) or `unknown`.
    pub who: &'static str,
}

fn field<'a>(token: &'a str, key: &str) -> Option<&'a str> {
    token.strip_prefix(key)?.strip_prefix('=')
}

/// The decisions a service logged, in order. Lines of any other kind are ignored.
pub fn parse_decisions(log: &str) -> Vec<Decision> {
    let mut out = Vec::new();
    for line in log.lines() {
        let Some(rest) = line.strip_prefix("workspace-service: recovery decision=") else {
            continue;
        };
        let mut decision = Decision::default();
        let mut tokens = rest.split_whitespace();
        decision.kind = tokens.next().unwrap_or("?").to_owned();
        let mut holder: Option<Holder> = None;
        for token in tokens {
            if let Some(open) = token.strip_prefix('[') {
                holder = Some(Holder::default());
                apply(holder.as_mut().unwrap(), open);
                if token.ends_with(']') {
                    decision.holders.extend(holder.take());
                }
            } else if let Some(h) = holder.as_mut() {
                apply(h, token);
                if token.ends_with(']') {
                    decision.holders.extend(holder.take());
                }
            } else if let Some(v) = field(token, "outcome") {
                decision.outcome = v.to_owned();
            } else if let Some(v) = field(token, "at") {
                decision.at = v.to_owned();
            } else if let Some(v) = field(token, "view") {
                decision.view = v.to_owned();
            } else if let Some(v) = field(token, "holders") {
                decision.total = v.parse().unwrap_or(0);
            } else if let Some(v) = field(token, "more") {
                decision.more = v.parse().unwrap_or(0);
            }
        }
        out.push(decision);
    }
    out
}

fn apply(holder: &mut Holder, token: &str) {
    let token = token.trim_end_matches(']');
    for (key, slot) in [
        ("pid", &mut holder.pid),
        ("start", &mut holder.start),
        ("comm", &mut holder.comm),
        ("why", &mut holder.why),
        ("errno", &mut holder.errno),
        ("registered", &mut holder.registered),
    ] {
        if let Some(v) = field(token, key) {
            *slot = v.to_owned();
        }
    }
}

/// The identity of one holder: pid, start, registered start and reason.
type HolderKey = (String, String, String, String);

fn holder_key(holder: &Holder) -> HolderKey {
    (
        holder.pid.clone(),
        holder.start.clone(),
        holder.registered.clone(),
        holder.why.clone(),
    )
}

/// One distinct (pid, start, registered, reason) holder and the decisions that named it.
struct Seen {
    holder: Holder,
    tags: Vec<String>,
}

impl Seen {
    fn new(holder: &Holder) -> Self {
        Self {
            holder: holder.clone(),
            tags: Vec::new(),
        }
    }
}

/// The reason label a record carries: a registered peer whose stat could not be read is
/// `stat_unreadable` and one whose stat could not be parsed is `stat_unparseable`, kept
/// distinct; any other reason is passed through for the record's own closed label set to
/// classify.
fn why_label(why: &str) -> &str {
    match why {
        "registered_stat_unreadable" => "stat_unreadable",
        "registered_stat_unparseable" => "stat_unparseable",
        other => other,
    }
}

/// Whether one exact process (pid with start identity) is still there, from one look at
/// its `/proc/<pid>/stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// The stat was read and its start matches.
    Alive,
    /// No such process, a zombie, or a confirmed start mismatch (the pid was reused).
    Departed,
    /// The stat could not be read or parsed: nothing says where the process went.
    Unknown,
}

impl Presence {
    pub fn label(self) -> &'static str {
        match self {
            Presence::Alive => "alive",
            Presence::Departed => "departed",
            Presence::Unknown => "unknown",
        }
    }
}

/// The kernel's process state letters (`proc(5)`, `/proc/<pid>/stat` field 3).
const STATE_LETTERS: &str = "RSDZTtWXxKPI";

/// The Linux grammar of the mandatory numeric fields 4..=21 of `/proc/<pid>/stat`
/// (`fs/proc/array.c`, `proc(5)`): `true` is a signed field (`-?[0-9]+`: ppid, pgrp,
/// session, tty_nr, tpgid, then cutime, cstime, priority, nice, num_threads and
/// itrealvalue), `false` an unsigned one (`[0-9]+`: flags, minflt, cminflt, majflt, cmajflt,
/// utime and stime). Field 22 (starttime) is unsigned too.
const FRAMING: [bool; 18] = [
    true, true, true, true, true, // 4..=8
    false, false, false, false, false, false, false, // 9..=15
    true, true, true, true, true, true, // 16..=21
];

/// One well-formed `/proc/<pid>/stat` record, read through field 22.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatRecord {
    /// Field 1: the numeric pid the record states for itself.
    pub pid: u32,
    /// Field 3: one of the kernel's state letters.
    pub state: char,
    /// Field 22: the start time in clock ticks since boot.
    pub started: u64,
}

fn unsigned(token: &str) -> Option<u64> {
    (!token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()))
        .then(|| token.parse().ok())
        .flatten()
}

fn signed(token: &str) -> Option<i64> {
    let digits = token.strip_prefix('-').unwrap_or(token);
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| token.parse().ok())
        .flatten()
}

/// The one strict reading of a `/proc/<pid>/stat` record, or `None` when the text is not a
/// well-formed stat through field 22: it must begin with the numeric pid and exactly ` (`,
/// the command name (field 2) may itself hold spaces, parentheses and fake fields so the
/// fields after it are counted from the LAST `)`, a single space frames every field, the
/// state is one known letter, fields 4..=21 follow their signed/unsigned grammar and field
/// 22 is an unsigned decimal `u64`. A record that is merely long enough is not an
/// observation. Fields after 22 are not read.
pub fn parse_record(text: &str) -> Option<StatRecord> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let (head, rest) = text.rsplit_once(')')?;
    let (pid, _comm) = head.split_once(" (")?;
    let pid = u32::try_from(unsigned(pid)?).ok().filter(|p| *p != 0)?;
    let mut fields = rest.strip_prefix(' ')?.split(' ');
    let state = fields.next()?;
    let mut letters = state.chars();
    let state = letters.next().filter(|_| letters.next().is_none())?;
    if !STATE_LETTERS.contains(state) {
        return None;
    }
    for is_signed in FRAMING {
        let field = fields.next()?;
        let valid = if is_signed {
            signed(field).is_some()
        } else {
            unsigned(field).is_some()
        };
        if !valid {
            return None;
        }
    }
    let started = unsigned(fields.next()?)?;
    Some(StatRecord {
        pid,
        state,
        started,
    })
}

/// The state letter and start time (field 22) of a well-formed record; see
/// [`parse_record`]. The record's own pid is validated but not compared here; use
/// [`classify_stat_for`] to bind it to the queried pid.
pub fn parse_stat(text: &str) -> Option<(char, u64)> {
    parse_record(text).map(|r| (r.state, r.started))
}

/// Classifies the outcome of reading `/proc/<pid>/stat` against the start identity
/// (field 22) a decision attached, from a typed observation compared only after it is
/// complete. The classification is total: `Alive` only for a readable, well-formed stat
/// of a live (not zombie, not dead) process whose start equals the numeric registered
/// one; `Departed` only on exit or mismatch evidence (a missing process, a zombie or dead
/// state, or another numeric start: the pid was reused); `Unknown` for everything else
/// (unreadable, malformed, invalid state, non-numeric start or registered start, empty).
pub fn classify_stat(stat: Result<&str, &std::io::Error>, start: &str) -> Presence {
    judge(None, stat, start).0
}

/// [`classify_stat`] for the stat of one queried pid: a well-formed record that states a
/// different pid is another process's observation, never evidence about this one, and is
/// `Unknown`.
pub fn classify_stat_for(pid: u32, stat: Result<&str, &std::io::Error>, start: &str) -> Presence {
    judge(Some(pid), stat, start).0
}

/// [`classify_stat_for`] with the reason of the answer, so an `Unknown` keeps its own
/// label: `stat_unreadable` (a read error that is not a missing process),
/// `stat_unparseable` (the text is not a well-formed record), `registered_unparseable`
/// (the registered start is not a number) or `pid_mismatch` (the record is another pid's).
/// `Departed` is only `no_process`, `zombie` or `start_mismatch`; `Alive` is `match`.
pub fn classify_stat_why(
    pid: u32,
    stat: Result<&str, &std::io::Error>,
    start: &str,
) -> (Presence, &'static str) {
    judge(Some(pid), stat, start)
}

fn judge(
    pid: Option<u32>,
    stat: Result<&str, &std::io::Error>,
    start: &str,
) -> (Presence, &'static str) {
    let registered = registered_start(start);
    let text = match stat {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => {
            // No process answers, but an identity that is not a number says nothing about
            // which process went away.
            return if registered.is_some() {
                (Presence::Departed, "no_process")
            } else {
                (Presence::Unknown, "registered_unparseable")
            };
        }
        Err(_) => return (Presence::Unknown, "stat_unreadable"),
    };
    let Some(record) = parse_record(text) else {
        return (Presence::Unknown, "stat_unparseable");
    };
    if pid.is_some_and(|queried| queried != record.pid) {
        return (Presence::Unknown, "pid_mismatch");
    }
    let Some(registered) = registered else {
        return (Presence::Unknown, "registered_unparseable");
    };
    if matches!(record.state, 'Z' | 'X' | 'x') {
        (Presence::Departed, "zombie")
    } else if record.started != registered {
        (Presence::Departed, "start_mismatch")
    } else {
        (Presence::Alive, "match")
    }
}

/// A record value: only the closed alphabet a record accepts, at most `max` characters
/// (never more than 48), `none` when nothing is left.
fn token(text: &str, max: usize) -> String {
    let t: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_.:@+-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(max.min(48))
        .collect();
    if t.is_empty() {
        "none".to_owned()
    } else {
        t
    }
}

/// `text` when it is a decimal number a record accepts: one to 20 digits that fit a
/// `u64`, exactly what the typed capture parses. A 20-digit decimal above `u64::MAX` is
/// not one, so no record the producer writes can be refused by the capture for its range.
fn numeric(text: &str) -> Option<&str> {
    (!text.is_empty()
        && text.len() <= 20
        && text.bytes().all(|b| b.is_ascii_digit())
        && text.parse::<u64>().is_ok())
    .then_some(text)
}

/// A registered start identity (a start time in clock ticks, `/proc/<pid>/stat` field 22)
/// as a number, or `None` when it is not a decimal that fits a `u64`. The one conversion
/// the classifier, the final-look records and the holder records share: an identity that
/// is not a number is unknown, never a departure and never a mismatch.
pub fn registered_start(text: &str) -> Option<u64> {
    numeric(text).and_then(|digits| digits.parse().ok())
}

fn record(kind: &str, fields: &[(&str, String)]) -> String {
    let mut line = format!("{RESTART_RECORD_PREFIX}{kind}");
    for (key, value) in fields {
        line.push_str(&format!(" {key}={value}"));
    }
    line
}

/// What a snapshot taken at the deadline saw.
pub enum Snapshot {
    /// The observation itself failed (the error kind).
    Unobservable(String),
    Seen {
        /// Opaque candidates found.
        opaque: usize,
        /// Whether a readable project peer was found.
        project_peer_visible: bool,
        /// The opaque candidates named (pid), with whose they are.
        peers: Vec<(String, &'static str)>,
    },
}

pub struct Inputs<'a> {
    /// What stalled, e.g. `answered_delivery_after_20s`.
    pub what: &'a str,
    /// The task's own state, e.g. `RECOVERING/native_session_outcome_unknown`.
    pub state: &'a str,
    /// The service's log, or why it could not be read.
    pub log: Result<String, String>,
    /// `NATIVE_PROCESS_SETTLED` events recorded so far (`None` when unreadable).
    pub settled_events: Option<i64>,
    /// What the test knows of one named holder now.
    pub annotate: &'a dyn Fn(&Holder) -> Standing,
    /// A snapshot taken at the deadline; shown as that and never as a decision.
    pub snapshot: Snapshot,
    /// The owned peers' looks at the last failed poll of the wait that stalled (empty when
    /// that wait polled no peers). They are listed apart from, and before, the holders a
    /// decision named.
    pub looks: &'a [PeerLook],
}

/// The final looks of the owned peers as records, the ones that did not confirmably leave
/// first (`alive`, then `unknown`; a departed peer last), at most [`LOOKS_SHOWN`], and how
/// many were left out. Each is the saved observation of the wait's last failed poll.
fn look_records(looks: &[PeerLook]) -> (Vec<String>, usize) {
    let mut order: Vec<&PeerLook> = looks.iter().collect();
    order.sort_by_key(|l| match l.presence {
        Presence::Alive => 0,
        Presence::Unknown => 1,
        Presence::Departed => 2,
    });
    let lines = order
        .iter()
        .take(LOOKS_SHOWN)
        .map(|l| {
            record(
                "look",
                &[
                    ("pid", l.pid.to_string()),
                    // An identity that is not a number is said to be unknown, never guessed.
                    (
                        "registered",
                        numeric(&l.start).unwrap_or("unknown").to_owned(),
                    ),
                    ("now", l.presence.label().to_owned()),
                    ("why", l.why.to_owned()),
                ],
            )
        })
        .collect();
    (lines, order.len().saturating_sub(LOOKS_SHOWN))
}

/// The records, one `\n`-separated line per fact, each a valid restart failure record, at
/// most [`MAX_RESTART_RECORDS`] so the capture never has to drop one. They come in priority
/// order: the `deadline`, then the decision `summary` and `fence` (which holders the latest
/// recorded fencing decision named), then the wait's own final `look`s, then the holders
/// (the latest fence's first), then `overflow`, then the deadline `snapshot`. The holders
/// and the snapshot's peers take the room the first ones leave.
pub fn render(input: &Inputs<'_>) -> String {
    let (look_lines, not_looked) = look_records(input.looks);
    // listed, not_listed, not_named of a holder list that did not fit whole.
    let mut overflow: Option<(usize, usize, usize)> = None;
    let mut lines = vec![record(
        "deadline",
        &[
            ("what", token(input.what, 48)),
            ("state", token(input.state, 48)),
        ],
    )];
    let settled = input
        .settled_events
        .map_or_else(|| "unreadable".to_owned(), |n| n.to_string());
    match &input.log {
        Err(why) => {
            lines.push(record(
                "log_unreadable",
                &[("reason", token(why, 48)), ("settled_events", settled)],
            ));
            lines.extend(look_lines.iter().cloned());
        }
        Ok(log) => {
            let all = parse_decisions(log);
            if all.is_empty() {
                // Not a clear decision: nothing was observed.
                lines.push(record(
                    "no_decision",
                    &[
                        ("reason", "none_logged".to_owned()),
                        ("settled_events", settled),
                    ],
                ));
                lines.extend(look_lines.iter().cloned());
            } else {
                let count = |kind: &str, outcome: &str| {
                    all.iter()
                        .filter(|d| d.kind == kind && d.outcome == outcome)
                        .count()
                };
                let mut views: Vec<&str> = all.iter().map(|d| d.view.as_str()).collect();
                views.sort();
                views.dedup();
                let last = all.last().unwrap();
                lines.push(record(
                    "summary",
                    &[
                        ("view", token(&views.join("+"), 48)),
                        ("decisions", all.len().to_string()),
                        ("startup_clear", count("startup", "clear").to_string()),
                        ("startup_fenced", count("startup", "fenced").to_string()),
                        (
                            "startup_unreadable",
                            count("startup", "unreadable").to_string(),
                        ),
                        ("recheck_clear", count("recheck", "clear").to_string()),
                        ("recheck_fenced", count("recheck", "fenced").to_string()),
                        (
                            "recheck_unreadable",
                            count("recheck", "unreadable").to_string(),
                        ),
                        ("settled_events", settled),
                        (
                            "last",
                            token(&format!("{}:{}@{}", last.kind, last.outcome, last.at), 48),
                        ),
                    ],
                ));
                // The latest recorded fencing decision and who it named, as its own record:
                // an explicit empty (it named nobody), the holders it counted but did not
                // name, and how many decisions came after it (a later clear). Holders it
                // named carry `latest=yes`; nothing is rebuilt from earlier decisions.
                lines.push(match all.iter().rposition(|d| d.outcome == "fenced") {
                    None => record("fence", &[("state", "none".to_owned())]),
                    Some(at) => {
                        let fence = &all[at];
                        record(
                            "fence",
                            &[
                                ("state", "fenced".to_owned()),
                                (
                                    "last",
                                    token(
                                        &format!("{}:{}@{}", fence.kind, fence.outcome, fence.at),
                                        48,
                                    ),
                                ),
                                ("named", fence.holders.len().to_string()),
                                ("more", fence.more.to_string()),
                                ("after", (all.len() - 1 - at).to_string()),
                            ],
                        )
                    }
                });
                lines.extend(look_lines.iter().cloned());
                // Every distinct holder any decision named, including one that has since
                // left. One peer that counted for different reasons in different decisions
                // is one entry per reason, each with the decisions it applied to.
                let mut seen: BTreeMap<HolderKey, Seen> = BTreeMap::new();
                for decision in &all {
                    for holder in &decision.holders {
                        let entry = seen
                            .entry(holder_key(holder))
                            .or_insert_with(|| Seen::new(holder));
                        let tag = format!("{}_{}", decision.kind, decision.outcome);
                        if !entry.tags.contains(&tag) {
                            entry.tags.push(tag);
                        }
                    }
                }
                // The bounded slots go first to the holders the latest fencing decision
                // itself named (its recorded list, never rebuilt from other lines), in
                // identity order, and only then to history, also in identity order. A
                // decision that named nobody reserves nothing. Overflow is counted either
                // way, so the order only decides which identities fit.
                let latest: Vec<HolderKey> = all
                    .iter()
                    .rev()
                    .find(|d| d.outcome == "fenced")
                    .map(|d| d.holders.iter().map(holder_key).collect())
                    .unwrap_or_default();
                let (current, history): (Vec<_>, Vec<_>) =
                    seen.iter().partition(|(key, _)| latest.contains(key));
                let (mut listed, mut unidentifiable) = (0usize, 0usize);
                // The room the holders may take: the shared record budget less what is
                // already written, the overflow line they may owe and the snapshot header.
                let holder_room =
                    HOLDERS_SHOWN.min(MAX_RESTART_RECORDS.saturating_sub(lines.len() + 2));
                let current_keys: Vec<HolderKey> =
                    current.iter().map(|(key, _)| (*key).clone()).collect();
                for entry in current.into_iter().chain(history).map(|(_, entry)| entry) {
                    let holder = &entry.holder;
                    let Some(pid) = numeric(&holder.pid) else {
                        // Not even a pid: it cannot be named.
                        unidentifiable += 1;
                        continue;
                    };
                    if listed == holder_room {
                        continue;
                    }
                    listed += 1;
                    // What the decision's scan read, else only what the registry claimed:
                    // never a start the decision did not have.
                    let observed = numeric(&holder.start);
                    let registered = numeric(&holder.registered);
                    let identity = observed.or(registered);
                    let standing = match identity {
                        Some(identity) => (input.annotate)(&Holder {
                            start: identity.to_owned(),
                            ..holder.clone()
                        }),
                        None => Standing {
                            now: "unknown",
                            who: "unknown",
                        },
                    };
                    let mut fields = vec![
                        ("pid", pid.to_owned()),
                        ("start", observed.unwrap_or("unobserved").to_owned()),
                    ];
                    if let Some(registered) = registered {
                        fields.push(("registered", registered.to_owned()));
                    }
                    if !matches!(holder.comm.as_str(), "" | "?") {
                        fields.push(("comm", token(&holder.comm, 15)));
                    }
                    fields.push(("why", token(why_label(&holder.why), 48)));
                    if let Some(errno) = numeric(&holder.errno) {
                        fields.push(("errno", errno.to_owned()));
                    }
                    fields.push(("seen", token(&entry.tags.join("+"), 48)));
                    fields.push(("now", standing.now.to_owned()));
                    fields.push(("who", standing.who.to_owned()));
                    if current_keys.contains(&holder_key(holder)) {
                        fields.push(("latest", "yes".to_owned()));
                    }
                    lines.push(record("holder", &fields));
                }
                let hidden = seen.len().saturating_sub(listed);
                let unnamed = all.iter().map(|d| d.more).max().unwrap_or(0);
                if hidden > 0 || unnamed > 0 || unidentifiable > 0 {
                    overflow = Some((listed, hidden, unnamed));
                }
            }
        }
    }
    if overflow.is_some() || not_looked > 0 {
        let mut fields = Vec::new();
        if let Some((listed, hidden, unnamed)) = overflow {
            fields.push(("listed", listed.to_string()));
            fields.push(("not_listed", hidden.to_string()));
            fields.push(("not_named", unnamed.to_string()));
        }
        if not_looked > 0 {
            fields.push(("not_looked", not_looked.to_string()));
        }
        lines.push(record("overflow", &fields));
    }
    // The snapshot header is always listed; its peers take whatever room is left.
    let snapshot_peers = SNAPSHOT_PEERS.min(MAX_RESTART_RECORDS.saturating_sub(lines.len() + 1));
    match &input.snapshot {
        Snapshot::Unobservable(kind) => lines.push(record(
            "snapshot",
            &[
                ("at", "deadline".to_owned()),
                ("reason", token(&format!("unobservable_{kind}"), 48)),
            ],
        )),
        Snapshot::Seen {
            opaque,
            project_peer_visible,
            peers,
        } => {
            let reason = if *project_peer_visible {
                "project_peer_visible"
            } else {
                "none_visible"
            };
            lines.push(record(
                "snapshot",
                &[
                    ("at", "deadline".to_owned()),
                    ("opaque", opaque.to_string()),
                    ("reason", reason.to_owned()),
                ],
            ));
            for (pid, who) in peers.iter().take(snapshot_peers) {
                if let Some(pid) = numeric(pid) {
                    lines.push(record(
                        "snapshot",
                        &[
                            ("at", "deadline".to_owned()),
                            ("pid", pid.to_owned()),
                            ("who", (*who).to_owned()),
                        ],
                    ));
                }
            }
        }
    }
    lines.join("\n")
}

type Fields = BTreeMap<String, String>;

/// The valid restart failure records of `text`: their kind and key/value fields.
fn records(text: &str) -> Vec<(String, Fields)> {
    text.lines()
        .filter(|l| restart_failure_record(l))
        .map(|l| {
            let mut tokens = l[RESTART_RECORD_PREFIX.len()..].split(' ');
            let kind = tokens.next().unwrap_or("").to_owned();
            let fields = tokens
                .filter_map(|t| t.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            (kind, fields)
        })
        .collect()
}

fn of_kind<'a>(all: &'a [(String, Fields)], kind: &str) -> Vec<&'a Fields> {
    all.iter()
        .filter(|(k, _)| k == kind)
        .map(|(_, f)| f)
        .collect()
}

/// Whether `stderr` is the one failure the held negative control exists to produce: an
/// answered-delivery deadline, reached after the service's startup decision and its
/// running-service recheck both named the owned blocker (`seen` carries both fences,
/// the summary counts both), the blocker still alive, and the wait's own final `look` at
/// that exact process (pid and registered start) saying `alive`/`match`: a separate
/// record from the holder, so a run in which the blocker was never in the owned set fails
/// even when a decision named it. Any other failure that merely
/// resembles it (the fences never both witnessed, another deadline, no live owned
/// blocker) is refused with its reason. Returns the blocker's `(pid, start)`: the same
/// identity the deadline's holder record, the fences and the owned process share.
pub fn held_delivery_timeout(stderr: &str) -> Result<(String, String), String> {
    let all = records(stderr);
    let deadlines = of_kind(&all, "deadline");
    let [deadline] = deadlines.as_slice() else {
        return Err(format!(
            "expected one deadline record, found {}",
            deadlines.len()
        ));
    };
    let what = deadline.get("what").map_or("", String::as_str);
    if !what.starts_with("answered_delivery") {
        return Err(format!(
            "the deadline is {what:?}, not the answered delivery"
        ));
    }
    let summaries = of_kind(&all, "summary");
    let [summary] = summaries.as_slice() else {
        return Err(format!(
            "expected one decision summary, found {}",
            summaries.len()
        ));
    };
    let count = |key: &str| {
        summary
            .get(key)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0)
    };
    if count("startup_fenced") == 0 || count("recheck_fenced") == 0 {
        return Err("the startup and recheck fences were not both witnessed".to_owned());
    }
    let holders: Vec<&Fields> = of_kind(&all, "holder")
        .into_iter()
        .filter(|h| {
            h.get("who").map(String::as_str) == Some("owned_blocker")
                && h.get("now").map(String::as_str) == Some("alive")
                && h.get("why").map(String::as_str) == Some("cwd_in_project")
                && h.get("seen").is_some_and(|s| {
                    let tags: Vec<&str> = s.split('+').collect();
                    tags.contains(&"startup_fenced") && tags.contains(&"recheck_fenced")
                })
        })
        .collect();
    let [one] = holders.as_slice() else {
        return Err(format!(
            "expected one live owned blocker named by both fences, found {}",
            holders.len()
        ));
    };
    let (pid, start) = (one["pid"].clone(), one["start"].clone());
    // The wait that stalled must itself have last looked at that exact process (its pid with
    // the identity the registry holds, which is what the decision read) and seen it alive:
    // the final look is a record of its own, apart from the holder a decision named.
    let registered = one.get("registered").unwrap_or(&start);
    let looked = of_kind(&all, "look")
        .into_iter()
        .filter(|l| {
            l.get("pid") == Some(&pid)
                && l.get("registered") == Some(registered)
                && l.get("now").map(String::as_str) == Some("alive")
                && l.get("why").map(String::as_str) == Some("match")
        })
        .count();
    if looked != 1 {
        return Err(format!(
            "expected one final look at the live owned blocker {pid} (registered {registered}) \
             from the stalled wait, found {looked}"
        ));
    }
    Ok((pid, start))
}

#[cfg(test)]
mod tests {
    use super::*;
    // Unused where the including harness-less target strips #[test].
    #[allow(unused_imports)]
    use cortex_core::lifecycle::completion::failure_excerpt;

    const FENCED: &str = "workspace-service: recovery decision=startup outcome=fenced at=1700000000 attempts=1 first=task-1/attempt-1 view=registry holders=2 [pid=4001 start=111 comm=codex-acp why=cwd_in_project errno=0] [pid=4002 start=222 comm=sh why=cwd_in_project errno=0]";
    const RECHECK: &str = "workspace-service: recovery decision=recheck outcome=fenced at=1700000015 attempts=1 first=task-1/attempt-1 view=registry holders=11 [pid=4001 start=111 comm=codex-acp why=cwd_in_project errno=0] [pid=4003 start=333 comm=codex-acp why=cwd_unreadable errno=13] more=9";
    const CLEAR: &str = "workspace-service: recovery decision=recheck outcome=clear at=1700000030 attempts=1 first=task-1/attempt-1 view=registry holders=0";

    fn annotate(h: &Holder) -> Standing {
        match h.pid.as_str() {
            "4001" => Standing {
                now: "alive",
                who: "owned_blocker",
            },
            "4002" => Standing {
                now: "departed",
                who: "registered_peer",
            },
            _ => Standing {
                now: "unknown",
                who: "unknown",
            },
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot::Seen {
            opaque: 1,
            project_peer_visible: false,
            peers: vec![("4001".into(), "owned_blocker")],
        }
    }

    fn inputs(what: &'static str, log: Result<String, String>) -> Inputs<'static> {
        Inputs {
            what,
            state: "RECOVERING/native_session_outcome_unknown",
            log,
            settled_events: Some(0),
            annotate: &annotate,
            snapshot: snapshot(),
            looks: &[],
        }
    }

    /// What the verifier retains: a long noisy stdout, cargo's own error lines, the
    /// panic with the records, the recent-event trail and the runner's stage record.
    fn verifier_output(records: &str) -> String {
        let mut out = String::new();
        for i in 0..120 {
            out.push_str(&format!("test failed_case_{i} ... ok\n"));
        }
        out.push_str("test result: ok. 120 passed; 0 failed; 0 ignored\n");
        for i in 0..40 {
            out.push_str(&format!(
                "error: unrelated cargo note {i}: {}\n",
                "n".repeat(120)
            ));
        }
        out.push_str("thread 'main' (1528661) panicked at crates/workspace-service/tests/native_desktop.rs:4883:9:\n");
        out.push_str(records);
        out.push_str("\nsignal SELECT 1\nrecent events: 1:A | 2:B\n");
        out.push_str("Step 1: exit=101, 533.92s\ntest-fast: step=1 stage=cargo exit=101\n");
        out
    }

    #[test]
    fn every_rendered_line_is_a_valid_record_that_survives_the_real_excerpt() {
        let log = format!("noise from the service\n{FENCED}\n{RECHECK}\n{CLEAR}\n");
        let text = render(&inputs("answered_delivery_after_20s", Ok(log)));
        assert!(text.lines().count() <= 12, "{text}");
        for l in text.lines() {
            assert!(restart_failure_record(l), "not a valid record: {l}");
        }
        let excerpt = failure_excerpt(&verifier_output(&text));
        assert!(excerpt.chars().count() <= 4000 && excerpt.lines().count() <= 40);
        for expected in [
            "test-fast: step=1 stage=cargo exit=101",
            "restart-failure: deadline what=answered_delivery_after_20s state=RECOVERING_native_session_outcome_unknown",
            "view=registry decisions=3 startup_clear=0 startup_fenced=1 startup_unreadable=0 recheck_clear=1 recheck_fenced=1",
            "last=recheck:clear@1700000030",
            "restart-failure: holder pid=4001 start=111 comm=codex-acp why=cwd_in_project errno=0 seen=startup_fenced+recheck_fenced now=alive who=owned_blocker",
            // The second holder, which a single long line would lose.
            "restart-failure: holder pid=4002 start=222 comm=sh why=cwd_in_project errno=0 seen=startup_fenced now=departed who=registered_peer",
            "holder pid=4003 start=333",
            // The decision named two of eleven holders: the rest is counted, not hidden.
            "restart-failure: overflow listed=3 not_listed=0 not_named=9",
            "restart-failure: snapshot at=deadline opaque=1 reason=none_visible",
        ] {
            assert!(excerpt.contains(expected), "{expected} missing from:\n{excerpt}");
        }
        // Passing tests never appear, and no record carries a path or an identifier slash.
        assert!(!excerpt.contains("... ok"), "{excerpt}");
        assert!(!text.contains('/') && !text.contains("task-1"), "{text}");
    }

    #[test]
    fn a_clear_decision_a_missing_one_and_an_unreadable_log_read_differently() {
        let clear = render(&inputs("restart_signal", Ok(format!("{CLEAR}\n"))));
        let none = render(&inputs(
            "restart_signal",
            Ok("workspace-service: ready\n".into()),
        ));
        let unreadable = render(&inputs("restart_signal", Err("errno 13".into())));
        assert!(
            clear.contains("recheck_clear=1 recheck_fenced=0") && !clear.contains("no_decision")
        );
        assert!(none.contains("restart-failure: no_decision reason=none_logged settled_events=0"));
        assert!(
            unreadable.contains("restart-failure: log_unreadable reason=errno_13 settled_events=0")
        );
        // The decision table's own failure is its own outcome.
        let table = "workspace-service: recovery decision=startup outcome=unreadable at=5 attempts=1 first=t/a view=system holders=1 table_unreadable errno=13";
        assert!(render(&inputs("restart_signal", Ok(format!("{table}\n"))))
            .contains("startup_unreadable=1"));
        for text in [&clear, &none, &unreadable] {
            for l in text.lines() {
                assert!(restart_failure_record(l), "{l}");
            }
            let excerpt = failure_excerpt(&verifier_output(text));
            assert!(
                excerpt.contains("restart-failure: deadline what=restart_signal"),
                "{excerpt}"
            );
        }
    }

    #[test]
    fn a_hostile_flood_of_holders_stays_bounded_and_sanitized() {
        let mut log = String::new();
        for round in 0..30 {
            log.push_str(&format!(
                "workspace-service: recovery decision=recheck outcome=fenced at={round} attempts=1 first=t/a view=registry holders=900"
            ));
            for pid in 0..8 {
                log.push_str(&format!(
                    " [pid={} start={round}{pid} comm=evil/../bin$(x) why=cwd_un/readable;rm errno=13]",
                    1000 * round + pid
                ));
            }
            // One holder without an exact identity.
            log.push_str(" [pid=7 start=? comm=? why=cwd_unreadable errno=13] more=892\n");
        }
        let text = render(&inputs("restart_signal", Ok(log)));
        assert!(text.lines().count() <= 12, "{text}");
        for l in text.lines() {
            assert!(restart_failure_record(l), "{l}");
        }
        assert!(
            text.contains("not_listed=") && text.contains("not_named=892"),
            "{text}"
        );
        for leaked in ["../", "$(", "evil/", ";rm", "/readable"] {
            assert!(!text.contains(leaked), "{leaked} leaked");
        }
        let excerpt = failure_excerpt(&verifier_output(&text));
        assert!(
            excerpt.contains("restart-failure: overflow listed=5"),
            "{excerpt}"
        );
    }

    /// One fencing decision as the service logs it: the holders it names (pid, with a
    /// start derived from it) and how many more it counted without naming them.
    fn fence(at: u32, named: &[&str], more: usize) -> String {
        let mut line = format!(
            "workspace-service: recovery decision=recheck outcome=fenced at={at} attempts=1 first=t/a view=registry holders={}",
            named.len() + more
        );
        for pid in named {
            line.push_str(&format!(
                " [pid={pid} start=77{pid} comm=codex-acp why=cwd_in_project errno=0]"
            ));
        }
        if more > 0 {
            line.push_str(&format!(" more={more}"));
        }
        line.push('\n');
        line
    }

    /// The holder pids of the rendered records, in order, and the text's records checked
    /// to be valid and within the record budget.
    fn holder_pids(text: &str) -> Vec<String> {
        assert!(text.lines().count() <= 12, "{text}");
        for l in text.lines() {
            assert!(restart_failure_record(l), "not a valid record: {l}");
        }
        text.lines()
            .filter_map(|l| l.strip_prefix("restart-failure: holder pid="))
            .map(|rest| rest.split(' ').next().unwrap_or("").to_owned())
            .collect()
    }

    /// What the producer did before the latest fence took the first slots: the five
    /// lowest identities of every holder any decision named.
    fn identity_order_take_five(log: &str) -> Vec<String> {
        let mut pids: Vec<String> = parse_decisions(log)
            .iter()
            .flat_map(|d| d.holders.iter().map(|h| h.pid.clone()))
            .collect();
        pids.sort();
        pids.dedup();
        pids.truncate(HOLDERS_SHOWN);
        pids
    }

    #[test]
    fn the_sole_latest_holder_survives_five_older_ones_through_the_real_excerpt() {
        // Five earlier fences each named a different peer that sorts first; the latest
        // recheck names only a different peer that sorts later.
        let mut log = String::new();
        for (at, pid) in ["1001", "1002", "1003", "1004", "1005"].iter().enumerate() {
            log.push_str(&fence(at as u32, &[*pid], 0));
        }
        log.push_str(&fence(9, &["9000"], 0));
        // Negative control: taking the lowest identities first, as the producer did, never
        // lists the latest holder, so this scenario does fail the previous selection.
        let before = identity_order_take_five(&log);
        assert_eq!(before, ["1001", "1002", "1003", "1004", "1005"]);
        assert!(!before.iter().any(|p| p == "9000"));

        let text = render(&inputs("answered_delivery_after_20s", Ok(log)));
        // The latest holder is first; the lowest history backfills the other slots.
        assert_eq!(
            holder_pids(&text),
            ["9000", "1001", "1002", "1003", "1004"],
            "{text}"
        );
        assert!(
            text.contains("restart-failure: overflow listed=5 not_listed=1 not_named=0"),
            "{text}"
        );
        // The same records survive the real capture consumer's bounded excerpt.
        let excerpt = failure_excerpt(&verifier_output(&text));
        assert!(excerpt.chars().count() <= 4000 && excerpt.lines().count() <= 40);
        assert!(
            excerpt.contains("restart-failure: holder pid=9000 start=779000 "),
            "{excerpt}"
        );
        assert!(excerpt.contains("holder pid=1004 "), "{excerpt}");
        assert!(!excerpt.contains("holder pid=1005 "), "{excerpt}");
        assert!(
            excerpt.contains("restart-failure: overflow listed=5 not_listed=1 not_named=0"),
            "{excerpt}"
        );
        assert!(
            excerpt.contains("startup_fenced=0") && excerpt.contains("recheck_fenced=6"),
            "{excerpt}"
        );
    }

    #[test]
    fn a_latest_fence_naming_more_than_the_slots_overflows_in_identity_order() {
        let log = format!(
            "{}{}",
            fence(1, &["1001"], 0),
            fence(
                2,
                &["2007", "2003", "2001", "2006", "2002", "2005", "2004"],
                4
            )
        );
        let text = render(&inputs("answered_delivery_after_20s", Ok(log)));
        // Only the latest decision's holders fill the slots, lowest identity first; the
        // older holder and the two latest ones that do not fit are counted, never listed.
        assert_eq!(
            holder_pids(&text),
            ["2001", "2002", "2003", "2004", "2005"],
            "{text}"
        );
        assert!(
            text.contains("restart-failure: overflow listed=5 not_listed=3 not_named=4"),
            "{text}"
        );
        assert!(!text.contains("pid=1001 "), "{text}");
        let excerpt = failure_excerpt(&verifier_output(&text));
        assert!(excerpt.contains("holder pid=2005 "), "{excerpt}");
        assert!(!excerpt.contains("holder pid=2006 "), "{excerpt}");
    }

    #[test]
    fn a_latest_fence_that_named_nobody_reserves_nothing_and_invents_nothing() {
        // The latest fence counted three holders but named none (`more=3`); the older
        // holders are history, listed in identity order, and none is made current.
        let log = format!(
            "{}{}{}",
            fence(1, &["1002"], 0),
            fence(2, &["1001"], 0),
            fence(3, &[], 3)
        );
        let text = render(&inputs("restart_signal", Ok(log)));
        assert_eq!(holder_pids(&text), ["1001", "1002"], "{text}");
        assert!(
            text.contains("restart-failure: overflow listed=2 not_listed=0 not_named=3"),
            "{text}"
        );
        // A latest fence that only names an unidentifiable holder reserves no slot either.
        let log = format!(
            "{}workspace-service: recovery decision=recheck outcome=fenced at=5 attempts=1 first=t/a view=registry holders=1 [pid=? start=? comm=? why=cwd_unreadable errno=13]\n",
            fence(1, &["1001"], 0)
        );
        let text = render(&inputs("restart_signal", Ok(log)));
        assert_eq!(holder_pids(&text), ["1001"], "{text}");
        assert!(
            text.contains("restart-failure: overflow listed=1"),
            "{text}"
        );
    }

    #[test]
    fn the_latest_fence_keeps_its_slots_when_a_clear_decision_follows_it() {
        // The fence of the latest decision that named holders stays the reserved set: a
        // later clear decision names nobody and does not erase what held the restart.
        let mut log = String::new();
        for (at, pid) in ["1001", "1002", "1003", "1004", "1005"].iter().enumerate() {
            log.push_str(&fence(at as u32, &[*pid], 0));
        }
        log.push_str(&fence(8, &["9000"], 0));
        log.push_str(
            "workspace-service: recovery decision=recheck outcome=clear at=9 attempts=1 first=t/a view=registry holders=0\n",
        );
        let text = render(&inputs("restart_signal", Ok(log)));
        assert_eq!(
            holder_pids(&text),
            ["9000", "1001", "1002", "1003", "1004"],
            "{text}"
        );
        assert!(text.contains("last=recheck:clear@9"), "{text}");
        // Without any fencing decision there is no holder to list or to reserve for.
        let only_clear = render(&inputs(
            "restart_signal",
            Ok("workspace-service: recovery decision=startup outcome=clear at=1 attempts=1 first=t/a view=registry holders=0\n".into()),
        ));
        assert!(holder_pids(&only_clear).is_empty(), "{only_clear}");
        assert!(!only_clear.contains("overflow"), "{only_clear}");
    }

    /// A holder is named by what its decision saw: a start the decision could not read
    /// keeps its pid and reason, a pid reused afterwards never takes over the identity,
    /// and a peer that counted for different reasons keeps each reason.
    #[test]
    fn a_holder_keeps_its_pid_reason_and_the_identity_its_decision_saw() {
        let render_of = |log: &str, annotate: &dyn Fn(&Holder) -> Standing| {
            render(&Inputs {
                what: "answered_delivery_after_20s",
                state: "RECOVERING/native_session_outcome_unknown",
                log: Ok(log.to_owned()),
                settled_events: Some(0),
                annotate,
                snapshot: snapshot(),
                looks: &[],
            })
        };
        let valid_and_kept = |text: &str| {
            for l in text.lines() {
                assert!(restart_failure_record(l), "not a valid record: {l}");
            }
            let excerpt = failure_excerpt(&verifier_output(text));
            for l in text.lines().filter(|l| l.contains(" holder ")) {
                assert!(excerpt.contains(l), "{l} missing from:\n{excerpt}");
            }
        };

        // (a) A registered peer whose stat could not be read: its start is explicitly
        // `unobserved` and the registry's expectation is kept apart as `registered`; a
        // peer of the whole table with no start either keeps its pid and reason.
        let log = "workspace-service: recovery decision=startup outcome=fenced at=1 attempts=1 first=t/a view=registry holders=2 [pid=4005 start=unobserved comm=? why=registered_stat_unreadable errno=13 registered=555] [pid=4006 start=unobserved comm=? why=cwd_unreadable errno=13]\n";
        let text = render_of(log, &annotate);
        valid_and_kept(&text);
        assert!(
            text.contains("restart-failure: holder pid=4005 start=unobserved registered=555 why=stat_unreadable errno=13 seen=startup_fenced now=unknown who=unknown"),
            "{text}"
        );
        assert!(
            text.contains("restart-failure: holder pid=4006 start=unobserved why=cwd_unreadable errno=13 seen=startup_fenced now=unknown who=unknown"),
            "{text}"
        );
        assert!(!text.contains("overflow"), "nothing was lost: {text}");

        // (b)+(c) The holder is gone, or its pid now belongs to a successor with another
        // start: the record still carries the identity the decision attached, and the
        // standing says where that identity went, never what the pid is now.
        let log = "workspace-service: recovery decision=startup outcome=fenced at=1 attempts=1 first=t/a view=registry holders=1 [pid=4001 start=111 comm=codex-acp why=cwd_in_project errno=0 registered=111]\n";
        let reused = |h: &Holder| {
            let live_start = "999"; // whatever holds the pid now
            Standing {
                now: if h.start == live_start {
                    "alive"
                } else {
                    "departed"
                },
                who: "unknown",
            }
        };
        let text = render_of(log, &reused);
        valid_and_kept(&text);
        assert!(
            text.contains("holder pid=4001 start=111 registered=111 comm=codex-acp why=cwd_in_project errno=0 seen=startup_fenced now=departed"),
            "{text}"
        );
        assert!(!text.contains("999"), "{text}");
        // A registry claim the decision's own read did not confirm shows both identities.
        let log = "workspace-service: recovery decision=recheck outcome=fenced at=1 attempts=1 first=t/a view=registry holders=1 [pid=4007 start=888 comm=codex-acp why=cwd_in_project errno=0 registered=777]\n";
        let text = render_of(log, &annotate);
        valid_and_kept(&text);
        assert!(
            text.contains("holder pid=4007 start=888 registered=777"),
            "{text}"
        );

        // (d) The same peer held the startup decision and the recheck for different
        // reasons: each reason is its own record with its own decisions.
        let startup = "workspace-service: recovery decision=startup outcome=fenced at=1 attempts=1 first=t/a view=registry holders=1 [pid=4001 start=111 comm=codex-acp why=cwd_in_project errno=0 registered=111]";
        let recheck = "workspace-service: recovery decision=recheck outcome=fenced at=2 attempts=1 first=t/a view=registry holders=1 [pid=4001 start=111 comm=codex-acp why=cwd_unreadable errno=13 registered=111]";
        let both = format!("{startup}\n{recheck}\n");
        let text = render_of(&both, &annotate);
        valid_and_kept(&text);
        assert!(
            text.contains("holder pid=4001 start=111 registered=111 comm=codex-acp why=cwd_in_project errno=0 seen=startup_fenced now=alive who=owned_blocker"),
            "{text}"
        );
        assert!(
            text.contains("holder pid=4001 start=111 registered=111 comm=codex-acp why=cwd_unreadable errno=13 seen=recheck_fenced now=alive who=owned_blocker"),
            "{text}"
        );
        // Two different reasons are not one blocker named by both fences.
        assert!(held_delivery_timeout(&text)
            .unwrap_err()
            .contains("found 0"));
        // The same reason in both decisions stays one record naming both.
        let same = format!(
            "{startup}\n{}\n",
            recheck.replace("cwd_unreadable errno=13", "cwd_in_project errno=0")
        );
        let text = render_of(&same, &annotate);
        assert_eq!(text.matches(" holder pid=4001").count(), 1, "{text}");
        assert!(
            text.contains("seen=startup_fenced+recheck_fenced"),
            "{text}"
        );
    }

    fn stat_line(state: &str, start: &str) -> String {
        // Fields 3..: state, then 18 more before start (field 22).
        let filler = vec!["0"; 18].join(" ");
        format!("4001 (codex acp) {state} {filler} {start} 0 0")
    }

    /// The real classifier over stat content and read errors: alive only on a matching
    /// start, departed only on exit or mismatch evidence, unknown otherwise.
    #[test]
    fn the_classifier_never_calls_an_unreadable_stat_departed() {
        use std::io::{Error, ErrorKind};
        let s = stat_line("S", "111");
        assert_eq!(classify_stat(Ok(&s), "111"), Presence::Alive);
        assert_eq!(
            classify_stat(Ok(&s), "222"),
            Presence::Departed,
            "pid reuse"
        );
        assert_eq!(
            classify_stat(Ok(&stat_line("Z", "111")), "111"),
            Presence::Departed
        );
        assert_eq!(
            classify_stat(Err(&Error::from(ErrorKind::NotFound)), "111"),
            Presence::Departed
        );
        assert_eq!(
            classify_stat(Err(&Error::from_raw_os_error(3)), "111"),
            Presence::Departed
        );
        assert_eq!(
            classify_stat(Err(&Error::from_raw_os_error(13)), "111"),
            Presence::Unknown
        );
        for garbled in ["", "no parenthesis", "1 (x) S 1 2"] {
            assert_eq!(
                classify_stat(Ok(garbled), "111"),
                Presence::Unknown,
                "{garbled}"
            );
        }
        assert_eq!(Presence::Unknown.label(), "unknown");
    }

    /// The closed classification table, through the real classifier: every row is one
    /// stat record (or read error) with the registered start and the one allowed answer.
    #[test]
    fn the_stat_classification_is_total_and_closed() {
        use std::io::{Error, ErrorKind};
        let filler = vec!["0"; 18].join(" ");
        let record = |comm: &str, state: &str, start: &str| {
            format!("4001 ({comm}) {state} {filler} {start} 0 0")
        };
        // Same shape with field 22 replaced and the state letter chosen freely.
        let full = |state: &str, start: &str| record("codex-acp", state, start);
        let tricky = record("a) b (c) S 9 (d", "S", "111");
        let rows: Vec<(&str, Result<String, Error>, &str, Presence)> = vec![
            ("valid match", Ok(full("S", "111")), "111", Presence::Alive),
            (
                "every live state letter",
                Ok(full("I", "111")),
                "111",
                Presence::Alive,
            ),
            (
                "numeric mismatch (pid reuse)",
                Ok(full("S", "222")),
                "111",
                Presence::Departed,
            ),
            ("zombie", Ok(full("Z", "111")), "111", Presence::Departed),
            ("dead", Ok(full("X", "111")), "111", Presence::Departed),
            (
                "dead (lowercase)",
                Ok(full("x", "111")),
                "111",
                Presence::Departed,
            ),
            (
                "no such file",
                Err(Error::from(ErrorKind::NotFound)),
                "111",
                Presence::Departed,
            ),
            (
                "no such process",
                Err(Error::from_raw_os_error(3)),
                "111",
                Presence::Departed,
            ),
            (
                "comm with ') ' and spaces",
                Ok(tricky),
                "111",
                Presence::Alive,
            ),
            (
                "garbled field 22",
                Ok(full("S", "garbled")),
                "123",
                Presence::Unknown,
            ),
            (
                "garbled field 22 of a zombie",
                Ok(full("Z", "garbled")),
                "123",
                Presence::Unknown,
            ),
            (
                "signed field 22",
                Ok(full("S", "-5")),
                "123",
                Presence::Unknown,
            ),
            (
                "overflowing field 22",
                Ok(full("S", "99999999999999999999999")),
                "123",
                Presence::Unknown,
            ),
            (
                "invalid state, matching start",
                Ok(full("Q", "111")),
                "111",
                Presence::Unknown,
            ),
            (
                "multi-letter state",
                Ok(full("SS", "111")),
                "111",
                Presence::Unknown,
            ),
            (
                "too few fields",
                Ok("1 (x) S 1 2".to_owned()),
                "111",
                Presence::Unknown,
            ),
            (
                "no space after comm",
                Ok("1 (x)S 1 2".to_owned()),
                "111",
                Presence::Unknown,
            ),
            ("empty", Ok(String::new()), "111", Presence::Unknown),
            (
                "permission denied",
                Err(Error::from_raw_os_error(13)),
                "111",
                Presence::Unknown,
            ),
            (
                "non-numeric registered start",
                Ok(full("S", "111")),
                "unobserved",
                Presence::Unknown,
            ),
            (
                "empty registered start",
                Ok(full("S", "111")),
                "",
                Presence::Unknown,
            ),
            (
                "missing process, non-numeric registered start",
                Err(Error::from(ErrorKind::NotFound)),
                "?",
                Presence::Unknown,
            ),
        ];
        for (name, stat, registered, expected) in rows {
            let seen = classify_stat(stat.as_deref(), registered);
            assert_eq!(seen, expected, "{name}");
        }
        // The parser itself returns the typed observation or nothing.
        assert_eq!(parse_stat(&full("S", "111")), Some(('S', 111)));
        assert_eq!(
            parse_stat(&record("a) b (c) S 9 (d", "R", "7")),
            Some(('R', 7))
        );
        assert_eq!(parse_stat(&full("S", "x1")), None);
        assert_eq!(parse_stat(&full("Q", "1")), None);
    }

    /// Negative control: the old comparison on the same malformed full-length records
    /// would have answered definitely, which is what the closed table above forbids.
    #[test]
    fn a_malformed_full_length_record_would_fool_a_bare_comparison() {
        let filler = vec!["0"; 18].join(" ");
        let garbled = format!("4001 (c) S {filler} garbled 0 0");
        let bad_state = format!("4001 (c) Q {filler} 111 0 0");
        let bare = |text: &str, start: &str| {
            let rest = text.rsplit_once(") ").unwrap().1;
            let mut fields = rest.split_whitespace();
            let (state, started) = (fields.next().unwrap(), fields.nth(18).unwrap());
            if state == "Z" || started != start {
                Presence::Departed
            } else {
                Presence::Alive
            }
        };
        assert_eq!(bare(&garbled, "123"), Presence::Departed);
        assert_eq!(bare(&bad_state, "111"), Presence::Alive);
        assert_eq!(classify_stat(Ok(&garbled), "123"), Presence::Unknown);
        assert_eq!(classify_stat(Ok(&bad_state), "111"), Presence::Unknown);
    }

    /// A well-formed record as the kernel prints it: `pid (comm) state` then fields 4..=21
    /// (a plausible live value in each), start (field 22) and two trailing fields.
    fn kernel_fields(start: &str) -> Vec<String> {
        // 4..=8 signed (tpgid is -1 for a daemon), 9..=15 unsigned, 16..=21 signed (nice -5).
        let mut f: Vec<String> = [
            "1", "4001", "4001", "0", "-1", "4194560", "10", "0", "2", "0", "7", "3", "0", "0",
            "20", "-5", "1", "0",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert_eq!(f.len(), 18);
        f.push(start.to_owned());
        f.extend(["1000".to_owned(), "2000".to_owned()]);
        f
    }

    fn kernel_stat(pid: &str, comm: &str, state: &str, fields: &[String]) -> String {
        format!("{pid} ({comm}) {state} {}", fields.join(" "))
    }

    /// The record framing through field 22, through the real classifier: a prefix, a numeric
    /// pid, an intervening field or a separator that is not what Linux prints is not an
    /// observation, even when field 3 and field 22 happen to line up.
    #[test]
    fn a_malformed_prefix_or_intervening_field_is_never_a_definite_answer() {
        use std::io::Error;
        let good = kernel_fields("111");
        let valid = kernel_stat("4001", "codex acp", "S", &good);
        assert_eq!(classify_stat(Ok(&valid), "111"), Presence::Alive);
        assert_eq!(classify_stat(Ok(&valid), "112"), Presence::Departed);
        let parsed = parse_record(&valid).expect("a kernel record parses");
        assert_eq!((parsed.pid, parsed.state, parsed.started), (4001, 'S', 111));
        // The kernel's trailing newline is part of the file, not of the record.
        assert_eq!(
            classify_stat(Ok(&format!("{valid}\n")), "111"),
            Presence::Alive
        );
        // Signed grammar: -1 (tpgid) and -5 (nice) are valid, `+1` and `-` are not.
        assert!(good.contains(&"-1".to_owned()) && good.contains(&"-5".to_owned()));

        let mut rows: Vec<(String, String)> = Vec::new();
        // Prefix: the pid and the opening delimiter removed, the suffix intact.
        let body = format!("{} {}", "S", good.join(" "));
        rows.push((
            "pid and opening paren removed".into(),
            format!("codex acp) {body}"),
        ));
        rows.push((
            "opening paren removed".into(),
            format!("4001 codex acp) {body}"),
        ));
        rows.push(("pid removed".into(), format!("(codex acp) {body}")));
        rows.push(("pid not numeric".into(), format!("abc (codex acp) {body}")));
        rows.push(("pid signed".into(), format!("-4001 (codex acp) {body}")));
        rows.push(("pid zero".into(), format!("0 (codex acp) {body}")));
        rows.push((
            "pid beyond u32".into(),
            format!("4294967296 (codex acp) {body}"),
        ));
        rows.push((
            "leading garbage before pid".into(),
            format!("x4001 (codex acp) {body}"),
        ));
        rows.push((
            "leading space before pid".into(),
            format!(" 4001 (codex acp) {body}"),
        ));
        rows.push((
            "two spaces before the paren".into(),
            format!("4001  (codex acp) {body}"),
        ));
        rows.push(("no closing paren".into(), format!("4001 (codex acp {body}")));
        // Framing around the state.
        rows.push((
            "no space after comm".into(),
            format!("4001 (c)S {}", good.join(" ")),
        ));
        rows.push((
            "two spaces after comm".into(),
            format!("4001 (c)  S {}", good.join(" ")),
        ));
        rows.push((
            "lowercase state".into(),
            kernel_stat("4001", "c", "s", &good),
        ));
        // Every intervening field, replaced in turn by garbage, by a sign, by nothing.
        for index in 0..18 {
            for (what, bad) in [
                ("garbage", "x"),
                ("plus sign", "+1"),
                ("bare minus", "-"),
                ("empty", ""),
            ] {
                let mut f = good.clone();
                f[index] = bad.to_owned();
                rows.push((
                    format!("field {} {what}", index + 4),
                    kernel_stat("4001", "c", "S", &f),
                ));
            }
        }
        // An unsigned field must not carry a sign (fields 9..=15 are indexes 5..=11).
        for index in 5..=11 {
            let mut f = good.clone();
            f[index] = "-1".to_owned();
            rows.push((
                format!("field {} signed", index + 4),
                kernel_stat("4001", "c", "S", &f),
            ));
        }
        // Overflowing intervening number, and a tab where a space belongs.
        let mut f = good.clone();
        f[6] = "99999999999999999999999".to_owned();
        rows.push((
            "field 10 overflow".into(),
            kernel_stat("4001", "c", "S", &f),
        ));
        rows.push((
            "tab separator".into(),
            valid.replacen(" 4001 4001", "\t4001 4001", 1),
        ));
        rows.push((
            "double space in the middle".into(),
            valid.replacen(" 4194560 ", "  4194560 ", 1),
        ));
        // Field 22 missing (record ends at field 21), or signed.
        rows.push((
            "ends at field 21".into(),
            kernel_stat("4001", "c", "S", &good[..18]),
        ));
        let mut f = good.clone();
        f[18] = "-111".to_owned();
        rows.push(("field 22 signed".into(), kernel_stat("4001", "c", "S", &f)));

        for (name, text) in &rows {
            assert_eq!(parse_record(text), None, "{name}: {text}");
            for registered in ["111", "112", "unobserved"] {
                assert_eq!(
                    classify_stat(Ok(text), registered),
                    Presence::Unknown,
                    "{name} against {registered}: {text}"
                );
                assert_eq!(
                    classify_stat_for(4001, Ok(text), registered),
                    Presence::Unknown,
                    "{name} (pid-bound) against {registered}: {text}"
                );
            }
        }
        // Malformed-but-full-length records never carry a zombie or mismatch verdict either.
        let zombie_garbled = kernel_stat("4001", "c", "Z", &{
            let mut f = good.clone();
            f[3] = "x".to_owned();
            f
        });
        assert_eq!(classify_stat(Ok(&zombie_garbled), "111"), Presence::Unknown);

        // The valid neighbours of the same shapes stay definite: embedded parentheses,
        // spaces and a convincing fake record inside comm, every live state letter.
        let fake = "x) S 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 999 (y";
        for comm in [
            "a) b (c) S 9 (d",
            "((",
            "))",
            " ",
            "",
            fake,
            "4002 (inner) R",
        ] {
            let text = kernel_stat("4001", comm, "R", &good);
            assert_eq!(
                parse_record(&text).map(|r| (r.pid, r.started)),
                Some((4001, 111)),
                "{text}"
            );
            assert_eq!(
                classify_stat_for(4001, Ok(&text), "111"),
                Presence::Alive,
                "{text}"
            );
            assert_eq!(
                classify_stat_for(4001, Ok(&text), "999"),
                Presence::Departed,
                "{text}"
            );
        }
        for state in ["R", "S", "D", "T", "t", "W", "K", "P", "I"] {
            let text = kernel_stat("4001", "c", state, &good);
            assert_eq!(classify_stat(Ok(&text), "111"), Presence::Alive, "{state}");
        }
        for state in ["Z", "X", "x"] {
            let text = kernel_stat("4001", "c", state, &good);
            assert_eq!(
                classify_stat(Ok(&text), "111"),
                Presence::Departed,
                "{state}"
            );
        }
        // I/O cases stay distinct from parse cases.
        assert_eq!(
            classify_stat_why(4001, Err(&Error::from_raw_os_error(13)), "111"),
            (Presence::Unknown, "stat_unreadable")
        );
        assert_eq!(
            classify_stat_why(4001, Ok(&rows[0].1), "111"),
            (Presence::Unknown, "stat_unparseable")
        );
    }

    /// A stat that states another pid is another process's observation: it is neither
    /// alive nor departed for the queried pid, and a missing process is departed only
    /// against a numeric registered start.
    #[test]
    fn a_record_of_another_pid_is_never_evidence_about_the_queried_one() {
        use std::io::{Error, ErrorKind};
        let text = kernel_stat("4001", "codex", "S", &kernel_fields("111"));
        assert_eq!(
            classify_stat_why(4001, Ok(&text), "111"),
            (Presence::Alive, "match")
        );
        assert_eq!(
            classify_stat_why(4001, Ok(&text), "222"),
            (Presence::Departed, "start_mismatch")
        );
        let zombie = kernel_stat("4001", "codex", "Z", &kernel_fields("111"));
        assert_eq!(
            classify_stat_why(4001, Ok(&zombie), "111"),
            (Presence::Departed, "zombie")
        );
        for other in [4000, 4002, 1, u32::MAX] {
            // Same start, different pid: the old reading called this Alive; another start,
            // Departed. Neither is a statement about the queried pid.
            for registered in ["111", "222"] {
                assert_eq!(
                    classify_stat_why(other, Ok(&text), registered),
                    (Presence::Unknown, "pid_mismatch"),
                    "queried {other} against {registered}"
                );
            }
            assert_eq!(
                classify_stat_why(other, Ok(&zombie), "111"),
                (Presence::Unknown, "pid_mismatch")
            );
        }
        assert_eq!(
            classify_stat_why(4001, Err(&Error::from(ErrorKind::NotFound)), "111"),
            (Presence::Departed, "no_process")
        );
        assert_eq!(
            classify_stat_why(4001, Err(&Error::from_raw_os_error(3)), "111"),
            (Presence::Departed, "no_process")
        );
        assert_eq!(
            classify_stat_why(4001, Err(&Error::from(ErrorKind::NotFound)), "unobserved"),
            (Presence::Unknown, "registered_unparseable")
        );
        assert_eq!(
            classify_stat_why(4001, Ok(&text), "unobserved"),
            (Presence::Unknown, "registered_unparseable")
        );
        assert_eq!(
            classify_stat_why(4001, Err(&Error::from(ErrorKind::PermissionDenied)), "111"),
            (Presence::Unknown, "stat_unreadable")
        );
        assert_eq!(
            classify_stat_why(4001, Err(&Error::from_raw_os_error(5)), "111"),
            (Presence::Unknown, "stat_unreadable")
        );
        assert_eq!(
            classify_stat_why(4001, Ok(""), "111"),
            (Presence::Unknown, "stat_unparseable")
        );
    }

    /// Negative control for the framing contract: the previous reading (only the text after
    /// the last `)`, field 3 and field 22) answers definitely on a record whose pid and
    /// opening delimiter are gone, or whose intervening field is garbage; the classifier
    /// above does not.
    #[test]
    fn the_previous_last_paren_reading_would_fool_a_record_without_its_frame() {
        let previous = |text: &str, start: u64| {
            let (_, rest) = text.rsplit_once(')')?;
            if !rest.starts_with(' ') {
                return None;
            }
            let mut fields = rest.split_whitespace();
            let state = fields.next()?.chars().next()?;
            if !STATE_LETTERS.contains(state) {
                return None;
            }
            let started: u64 = fields.nth(18)?.parse().ok()?;
            Some(if matches!(state, 'Z' | 'X' | 'x') || started != start {
                Presence::Departed
            } else {
                Presence::Alive
            })
        };
        let good = kernel_fields("111");
        let valid = kernel_stat("4001", "codex", "S", &good);
        let frameless = format!("codex) S {}", good.join(" "));
        let mut garbage = good.clone();
        garbage[2] = "x".to_owned();
        let garbled = kernel_stat("4001", "codex", "S", &garbage);
        // The valid record is read the same by both.
        assert_eq!(previous(&valid, 111), Some(Presence::Alive));
        assert_eq!(classify_stat(Ok(&valid), "111"), Presence::Alive);
        // Without its pid and opening paren, or with garbage in field 6: the previous
        // reading answers (Alive, or Departed against another start); the classifier cannot.
        assert_eq!(previous(&frameless, 111), Some(Presence::Alive));
        assert_eq!(previous(&frameless, 112), Some(Presence::Departed));
        assert_eq!(previous(&garbled, 111), Some(Presence::Alive));
        for text in [&frameless, &garbled] {
            assert_eq!(classify_stat(Ok(text), "111"), Presence::Unknown);
            assert_eq!(classify_stat(Ok(text), "112"), Presence::Unknown);
        }
    }

    /// A startup decision that could not read a registered peer's stat and a recheck that
    /// could not parse it stay two distinct records through rendering and canonicalization.
    #[test]
    fn unreadable_and_unparseable_registered_stats_stay_distinct() {
        let startup = "workspace-service: recovery decision=startup outcome=fenced at=1 attempts=1 first=t/a view=registry holders=1 [pid=4005 start=unobserved comm=? why=registered_stat_unreadable errno=13 registered=555]";
        let recheck = "workspace-service: recovery decision=recheck outcome=fenced at=2 attempts=1 first=t/a view=registry holders=1 [pid=4005 start=unobserved comm=? why=registered_stat_unparseable errno=0 registered=555]";
        let text = render(&inputs(
            "answered_delivery_after_20s",
            Ok(format!("{startup}\n{recheck}\n")),
        ));
        for l in text.lines() {
            assert!(restart_failure_record(l), "not a valid record: {l}");
        }
        let excerpt = failure_excerpt(&verifier_output(&text));
        for expected in [
            "why=stat_unreadable errno=13 seen=startup_fenced",
            "why=stat_unparseable errno=0 seen=recheck_fenced",
        ] {
            assert!(text.contains(expected), "{expected} missing from:\n{text}");
            assert!(
                excerpt.contains(expected),
                "{expected} missing from:\n{excerpt}"
            );
        }
    }

    #[test]
    fn the_service_decision_line_format_is_parsed_whole() {
        let parsed = parse_decisions(&format!("{FENCED}\n{CLEAR}\n"));
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            (
                parsed[0].kind.as_str(),
                parsed[0].outcome.as_str(),
                parsed[0].total,
                parsed[0].holders.len()
            ),
            ("startup", "fenced", 2, 2)
        );
        assert_eq!(parsed[0].holders[1].why, "cwd_in_project");
        assert_eq!((parsed[1].outcome.as_str(), parsed[1].total), ("clear", 0));
    }

    /// The held negative control's own oracle: the real shape is accepted with the
    /// blocker's identity, and every lookalike is refused with its reason.
    #[test]
    fn the_held_negative_control_accepts_only_the_answered_delivery_timeout() {
        let both = format!("{FENCED}\n{RECHECK}\n");
        let own_look = look(4001, "111", Presence::Alive, "match");
        let real = with_looks(
            "answered_delivery_after_20s",
            Ok(both.clone()),
            std::slice::from_ref(&own_look),
        );
        assert_eq!(
            held_delivery_timeout(&real),
            Ok(("4001".to_owned(), "111".to_owned()))
        );
        // The holder a decision named is not enough: the stalled wait's own final look at
        // that exact process must be there, alive and matching. The same output without it,
        // or with a look at another process, another identity or another verdict, is refused.
        for (case, looks) in [
            ("no look at all", vec![]),
            (
                "a look at another peer",
                vec![look(4002, "222", Presence::Alive, "match")],
            ),
            (
                "a look at another identity",
                vec![look(4001, "112", Presence::Alive, "match")],
            ),
            (
                "an unknown look",
                vec![look(4001, "111", Presence::Unknown, "stat_unreadable")],
            ),
            (
                "a departed look",
                vec![look(4001, "111", Presence::Departed, "zombie")],
            ),
        ] {
            let text = with_looks("answered_delivery_after_20s", Ok(both.clone()), &looks);
            let refused = held_delivery_timeout(&text)
                .expect_err(&format!("{case} was accepted as the matching final look"));
            assert!(refused.contains("final look"), "{case}: {refused}");
        }
        // Two looks at the blocker are not one wait's last poll.
        let twice = format!("{real}\n{}", own_look_line());
        assert!(held_delivery_timeout(&twice)
            .unwrap_err()
            .contains("found 2"));
        // The precondition wait failing instead (the recheck never named the blocker):
        // the same panic shape, exit status and live blocker, but not this failure.
        let precondition = render(&inputs(
            "owned_blocker_not_named",
            Ok(format!("{FENCED}\n")),
        ));
        let refused = held_delivery_timeout(&precondition).unwrap_err();
        assert!(refused.contains("not the answered delivery"), "{refused}");
        // The delivery deadline with only the startup fence witnessed.
        let one_fence = render(&inputs(
            "answered_delivery_after_20s",
            Ok(format!("{FENCED}\n")),
        ));
        assert!(held_delivery_timeout(&one_fence)
            .unwrap_err()
            .contains("not both witnessed"));
        // Both fences and the right deadline, but the blocker gone.
        let gone = |h: &Holder| Standing {
            now: if h.pid == "4001" {
                "departed"
            } else {
                "unknown"
            },
            who: "owned_blocker",
        };
        let departed = Inputs {
            what: "answered_delivery_after_20s",
            state: "RECOVERING/native_session_outcome_unknown",
            log: Ok(both.clone()),
            settled_events: Some(0),
            annotate: &gone,
            snapshot: snapshot(),
            looks: &[],
        };
        assert!(held_delivery_timeout(&render(&departed))
            .unwrap_err()
            .contains("found 0"));
        // No decision at all, another deadline, and plain noise.
        let none = render(&inputs("answered_delivery_after_20s", Ok(String::new())));
        assert!(held_delivery_timeout(&none).is_err());
        let other = render(&inputs("restart_signal_after_60s", Ok(both)));
        assert!(held_delivery_timeout(&other)
            .unwrap_err()
            .contains("not the answered delivery"));
        assert!(held_delivery_timeout("thread 'main' panicked").is_err());
        // A hostile line that only looks like a record is never believed.
        let forged =
            format!("{real}\nrestart-failure: deadline what=answered_delivery state=$(rm) pid=1");
        assert_eq!(
            held_delivery_timeout(&forged),
            Ok(("4001".to_owned(), "111".to_owned()))
        );
    }

    fn own_look_line() -> &'static str {
        "restart-failure: look pid=4001 registered=111 now=alive why=match"
    }

    fn look(pid: u32, start: &str, presence: Presence, why: &'static str) -> PeerLook {
        PeerLook {
            pid,
            start: start.to_owned(),
            presence,
            why,
        }
    }

    fn with_looks(what: &'static str, log: Result<String, String>, looks: &[PeerLook]) -> String {
        render(&Inputs {
            what,
            state: "RECOVERING/native_session_outcome_unknown",
            log,
            settled_events: Some(0),
            annotate: &annotate,
            snapshot: snapshot(),
            looks,
        })
    }

    fn record_lines(text: &str) -> Vec<&str> {
        assert!(text.lines().count() <= MAX_RESTART_RECORDS, "{text}");
        for l in text.lines() {
            assert!(restart_failure_record(l), "not a valid record: {l}");
        }
        text.lines().collect()
    }

    fn fence_line(text: &str) -> String {
        text.lines()
            .find(|l| l.starts_with("restart-failure: fence "))
            .unwrap_or("")
            .to_owned()
    }

    /// The pids of the holders the records mark `latest=yes`, in listing order.
    fn latest_pids(text: &str) -> Vec<String> {
        text.lines()
            .filter(|l| l.starts_with("restart-failure: holder ") && l.ends_with(" latest=yes"))
            .filter_map(|l| l.strip_prefix("restart-failure: holder pid="))
            .map(|rest| rest.split(' ').next().unwrap_or("").to_owned())
            .collect()
    }

    /// The records as they were before the fence membership existed: no `fence` line and no
    /// `latest` marker on a holder.
    fn without_membership(text: &str) -> Vec<String> {
        text.lines()
            .filter(|l| !l.starts_with("restart-failure: fence "))
            .map(|l| l.replace(" latest=yes", ""))
            .collect()
    }

    /// Identical history, a latest fence naming A alone versus A and B: the order, tags,
    /// summary and counts of the holders were the same, so no consumer could tell B as a
    /// current blocker from B as history. Now they differ in the fence record and in `latest`.
    #[test]
    fn the_latest_fence_membership_tells_a_current_blocker_from_history() {
        let earlier = fence(1, &["1001", "1002"], 0);
        let only_a = format!("{earlier}{}", fence(2, &["1001"], 0));
        let a_and_b = format!("{earlier}{}", fence(2, &["1001", "1002"], 0));
        let text_a = render(&inputs("answered_delivery_after_20s", Ok(only_a)));
        let text_ab = render(&inputs("answered_delivery_after_20s", Ok(a_and_b)));
        record_lines(&text_a);
        record_lines(&text_ab);
        // Negative control: without the membership the two outputs are the same text.
        assert_eq!(without_membership(&text_a), without_membership(&text_ab));
        assert_ne!(text_a, text_ab);
        assert_eq!(
            fence_line(&text_a),
            "restart-failure: fence state=fenced last=recheck:fenced@2 named=1 more=0 after=0"
        );
        assert_eq!(
            fence_line(&text_ab),
            "restart-failure: fence state=fenced last=recheck:fenced@2 named=2 more=0 after=0"
        );
        assert_eq!(latest_pids(&text_a), ["1001"]);
        assert_eq!(latest_pids(&text_ab), ["1001", "1002"]);
        // The same difference survives the real excerpt.
        for (text, named) in [(&text_a, "named=1"), (&text_ab, "named=2")] {
            let excerpt = failure_excerpt(&verifier_output(text));
            assert!(excerpt.contains(&fence_line(text)), "{named}: {excerpt}");
            assert_eq!(latest_pids(&excerpt), latest_pids(text), "{excerpt}");
        }
    }

    #[test]
    fn the_fence_record_is_explicit_for_none_empty_overflow_and_a_later_clear() {
        let render_of = |log: &str| render(&inputs("restart_signal", Ok(log.to_owned())));
        // No fencing decision was logged: explicit, and nobody is current.
        let clear_only = render_of(
            "workspace-service: recovery decision=startup outcome=clear at=1 attempts=1 first=t/a view=registry holders=0\n",
        );
        record_lines(&clear_only);
        assert_eq!(fence_line(&clear_only), "restart-failure: fence state=none");
        assert!(latest_pids(&clear_only).is_empty());
        // The latest fence counted holders but named nobody: an explicit empty, never
        // reconstructed from the earlier decisions, which are listed as history only.
        let nobody = render_of(&format!("{}{}", fence(1, &["1001"], 0), fence(3, &[], 3)));
        record_lines(&nobody);
        assert_eq!(
            fence_line(&nobody),
            "restart-failure: fence state=fenced last=recheck:fenced@3 named=0 more=3 after=0"
        );
        assert!(latest_pids(&nobody).is_empty(), "{nobody}");
        assert_eq!(holder_pids(&nobody), ["1001"]);
        // It named seven and counted four more: five fit, and the record says how many it
        // named and left out, so the omission is explicit.
        let many = render_of(&fence(
            2,
            &["2007", "2003", "2001", "2006", "2002", "2005", "2004"],
            4,
        ));
        record_lines(&many);
        assert_eq!(
            fence_line(&many),
            "restart-failure: fence state=fenced last=recheck:fenced@2 named=7 more=4 after=0"
        );
        assert_eq!(latest_pids(&many), ["2001", "2002", "2003", "2004", "2005"]);
        // A clear decision after the fence is `after=1`; the fence's holders stay current.
        let cleared = render_of(&format!(
            "{}workspace-service: recovery decision=recheck outcome=clear at=9 attempts=1 first=t/a view=registry holders=0\n",
            fence(8, &["9000"], 0)
        ));
        record_lines(&cleared);
        assert_eq!(
            fence_line(&cleared),
            "restart-failure: fence state=fenced last=recheck:fenced@8 named=1 more=0 after=1"
        );
        assert!(cleared.contains("last=recheck:clear@9"), "{cleared}");
        assert_eq!(latest_pids(&cleared), ["9000"]);
        // A named holder without an identity counts as named but cannot be marked.
        let anonymous = render_of(
            "workspace-service: recovery decision=recheck outcome=fenced at=5 attempts=1 first=t/a view=registry holders=1 [pid=? start=? comm=? why=cwd_unreadable errno=13]\n",
        );
        record_lines(&anonymous);
        assert_eq!(
            fence_line(&anonymous),
            "restart-failure: fence state=fenced last=recheck:fenced@5 named=1 more=0 after=0"
        );
        assert!(latest_pids(&anonymous).is_empty());
        // No decision and an unreadable log have no fence to describe.
        for text in [
            render_of("workspace-service: ready\n"),
            render(&inputs("restart_signal", Err("errno 13".into()))),
        ] {
            assert_eq!(fence_line(&text), "", "{text}");
        }
    }

    /// The final looks of the owned peers are records of their own, from the poll that
    /// failed: they carry the numeric pid, the registered start (or an explicit unknown) and
    /// the verdict with its reason, whether or not any decision named the peer.
    #[test]
    fn the_final_looks_are_listed_apart_from_the_holders_and_from_the_fence() {
        let looks = [
            look(4101, "200", Presence::Unknown, "stat_unreadable"),
            look(4100, "100", Presence::Alive, "match"),
            look(4102, "300", Presence::Departed, "zombie"),
            look(4103, "400", Presence::Departed, "no_process"),
            look(4104, "garbled", Presence::Unknown, "registered_unparseable"),
        ];
        // The latest fence names 1001 only: none of the looked peers is a holder.
        let text = with_looks(
            "held_peer_exit_after_gate_removed",
            Ok(fence(1, &["1001"], 0)),
            &looks,
        );
        let lines = record_lines(&text);
        // Blockers first (alive, then unknown), then a departed one; the rest are counted.
        assert_eq!(
            &lines[3..6],
            [
                "restart-failure: look pid=4100 registered=100 now=alive why=match",
                "restart-failure: look pid=4101 registered=200 now=unknown why=stat_unreadable",
                "restart-failure: look pid=4104 registered=unknown now=unknown why=registered_unparseable",
            ],
            "{text}"
        );
        assert!(lines[1].starts_with("restart-failure: summary "), "{text}");
        assert!(lines[2].starts_with("restart-failure: fence "), "{text}");
        assert!(
            lines[6].starts_with("restart-failure: holder pid=1001 "),
            "{text}"
        );
        assert!(
            text.contains("restart-failure: overflow not_looked=2"),
            "only the looks overflowed: {text}"
        );
        assert!(
            !text.contains("holder pid=4100") && !text.contains("holder pid=4101"),
            "{text}"
        );
        // The same looks lead the records of a missing and of an unreadable decision log.
        for text in [
            with_looks(
                "restart_signal",
                Ok("workspace-service: ready\n".into()),
                &looks[..2],
            ),
            with_looks("restart_signal", Err("errno 13".into()), &looks[..2]),
        ] {
            let lines = record_lines(&text);
            assert_eq!(
                &lines[2..4],
                [
                    "restart-failure: look pid=4100 registered=100 now=alive why=match",
                    "restart-failure: look pid=4101 registered=200 now=unknown why=stat_unreadable",
                ],
                "{text}"
            );
        }
        // Through the real excerpt.
        let excerpt = failure_excerpt(&verifier_output(&text));
        for l in &lines[3..6] {
            assert!(excerpt.contains(l), "{l} missing from:\n{excerpt}");
        }
        // Without looks the records are the ones the producer always printed (plus the fence).
        let plain = render(&inputs("restart_signal", Ok(fence(1, &["1001"], 0))));
        assert!(
            !plain.contains(" look ") && !plain.contains("not_looked"),
            "{plain}"
        );
    }

    /// Only a verdict the classifier can give is a look: the presence and the reason must be
    /// one of its pairs, the pid a nonzero number and the registered start a number or
    /// `unknown`. Everything else is dropped, never relabelled, and never copied.
    #[test]
    fn a_look_is_valid_only_for_a_pair_the_classifier_can_give() {
        use cortex_core::lifecycle::completion::{canonical_restart_record, RestartRecordSource};
        let pairs = [
            ("alive", "match"),
            ("departed", "no_process"),
            ("departed", "zombie"),
            ("departed", "start_mismatch"),
            ("unknown", "stat_unreadable"),
            ("unknown", "stat_unparseable"),
            ("unknown", "registered_unparseable"),
            ("unknown", "pid_mismatch"),
        ];
        for (now, why) in pairs {
            let line = format!("restart-failure: look pid=4001 registered=111 now={now} why={why}");
            assert_eq!(
                canonical_restart_record(&line, RestartRecordSource::Producer).as_deref(),
                Some(line.as_str())
            );
        }
        // Every other combination of the same labels is refused: 3 x 8 pairs, 8 allowed.
        let nows = ["alive", "departed", "unknown"];
        let whys: Vec<&str> = pairs.iter().map(|p| p.1).collect();
        let mut refused = 0;
        for now in nows {
            for why in whys.iter().copied() {
                let line =
                    format!("restart-failure: look pid=4001 registered=111 now={now} why={why}");
                if !pairs.contains(&(now, why)) {
                    refused += 1;
                    assert!(!restart_failure_record(&line), "{line}");
                }
            }
        }
        assert_eq!(refused, 16);
        for bad in [
            "restart-failure: look pid=0 registered=111 now=alive why=match",
            "restart-failure: look pid=4294967296 registered=111 now=alive why=match",
            "restart-failure: look pid=x registered=111 now=alive why=match",
            "restart-failure: look registered=111 now=alive why=match",
            "restart-failure: look pid=4001 now=alive why=match",
            "restart-failure: look pid=4001 registered=garbled now=alive why=match",
            "restart-failure: look pid=4001 registered=-1 now=alive why=match",
            "restart-failure: look pid=4001 registered=111 now=ALIVE why=match",
            "restart-failure: look pid=4001 registered=111 now=alive",
            "restart-failure: look pid=4001 registered=111 why=match",
            "restart-failure: look pid=4001 registered=111 now=alive why=match start=111",
            "restart-failure: look pid=4001 registered=111 now=alive why=match extra=1",
            "restart-failure: look pid=4001 pid=4002 registered=111 now=alive why=match",
            "restart-failure: look pid=4001 registered=111 now=alive why=sk-FAKE0123456789abcdef",
            "restart-failure: look pid=4001 registered=sk-FAKE0123456789abcdef now=alive why=match",
        ] {
            assert!(!restart_failure_record(bad), "{bad}");
            assert_eq!(
                canonical_restart_record(bad, RestartRecordSource::Producer),
                None
            );
        }
        // The fence record is as closed: its outcome is `fenced`, and `none` carries nothing.
        for bad in [
            "restart-failure: fence state=fenced last=recheck:clear@1 named=0 more=0 after=0",
            "restart-failure: fence state=fenced last=recheck:fenced@1 named=0 more=0",
            "restart-failure: fence state=fenced named=0 more=0 after=0",
            "restart-failure: fence state=none named=0",
            "restart-failure: fence state=maybe",
            "restart-failure: fence",
            "restart-failure: holder pid=4001 start=111 latest=no",
            "restart-failure: holder pid=4001 start=111 latest=true",
        ] {
            assert!(!restart_failure_record(bad), "{bad}");
        }
        assert!(restart_failure_record(
            "restart-failure: holder pid=4001 start=111 latest=yes"
        ));
        assert!(restart_failure_record(
            "restart-failure: overflow not_looked=4"
        ));
        // Every rendered look is one of the valid pairs: nothing the producer prints is refused.
        for (presence, why) in [
            (Presence::Alive, "match"),
            (Presence::Departed, "start_mismatch"),
            (Presence::Unknown, "pid_mismatch"),
        ] {
            let text = with_looks(
                "restart_signal",
                Err("errno 13".into()),
                &[look(4001, "111", presence, why)],
            );
            record_lines(&text);
        }
    }

    /// A registered start that is all digits but does not fit a `u64` (20 digits above
    /// `u64::MAX`) is one unknown identity through every stage: the classifier says
    /// `registered_unparseable` (never a departure or a mismatch), the final look keeps the
    /// pid and that reason with `registered=unknown`, the holder records name no start the
    /// capture would refuse, and the canonical capture and the real excerpt keep the lines.
    /// The largest value that fits is still a number.
    #[test]
    fn an_oversized_registered_start_is_unknown_in_the_classifier_the_look_and_the_capture() {
        use cortex_core::lifecycle::completion::{canonical_restart_record, RestartRecordSource};
        const BIG: &str = "18446744073709551616";
        const MAX: &str = "18446744073709551615";
        assert_eq!(registered_start(MAX), Some(u64::MAX));
        assert_eq!(registered_start(BIG), None);
        assert_eq!(registered_start("99999999999999999999"), None);
        assert_eq!(registered_start("123456789012345678901"), None);
        assert_eq!(registered_start(""), None);
        assert_eq!(registered_start("-1"), None);
        // The classifier: a readable stat, a missing process and an unreadable one.
        let stat = stat_line("S", "111");
        assert_eq!(
            classify_stat_why(4001, Ok(&stat), BIG),
            (Presence::Unknown, "registered_unparseable")
        );
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(
            classify_stat_why(4001, Err(&missing), BIG),
            (Presence::Unknown, "registered_unparseable")
        );
        assert_eq!(
            classify_stat_why(4001, Ok(&stat_line("S", MAX)), MAX),
            (Presence::Alive, "match")
        );
        // The final look next to a known live peer: both are listed, the oversized one as
        // unknown with its pid and reason.
        let looks = [
            look(4100, "100", Presence::Alive, "match"),
            look(4001, BIG, Presence::Unknown, "registered_unparseable"),
            look(4002, MAX, Presence::Alive, "match"),
        ];
        let text = with_looks(
            "held_peer_exit_after_gate_removed",
            Err("errno 13".into()),
            &looks,
        );
        let lines = record_lines(&text);
        let unknown =
            "restart-failure: look pid=4001 registered=unknown now=unknown why=registered_unparseable";
        let known = "restart-failure: look pid=4100 registered=100 now=alive why=match";
        let max = format!("restart-failure: look pid=4002 registered={MAX} now=alive why=match");
        assert!(
            lines.contains(&unknown) && lines.contains(&known) && lines.contains(&max.as_str()),
            "{text}"
        );
        assert!(!text.contains(BIG), "{text}");
        // The capture's own parser agrees on each line, and refuses the oversized decimal.
        for line in [unknown, known, max.as_str()] {
            assert_eq!(
                canonical_restart_record(line, RestartRecordSource::Producer).as_deref(),
                Some(line)
            );
        }
        let oversized = format!(
            "restart-failure: look pid=4001 registered={BIG} now=unknown why=registered_unparseable"
        );
        assert_eq!(
            canonical_restart_record(&oversized, RestartRecordSource::Producer),
            None
        );
        // The real excerpt keeps what the producer wrote.
        let excerpt = failure_excerpt(&verifier_output(&text));
        for line in [unknown, known, max.as_str()] {
            assert!(excerpt.contains(line), "{line} missing from:\n{excerpt}");
        }
        // A holder a decision named with an oversized start keeps its pid and states no start.
        let log = format!(
            "workspace-service: recovery decision=startup outcome=fenced at=1 attempts=1 first=t/a view=registry holders=1 [pid=4001 start={BIG} comm=codex-acp why=cwd_in_project errno=0 registered={BIG}]\n"
        );
        let text = render(&inputs("restart_signal", Ok(log)));
        let lines = record_lines(&text);
        let holder = lines
            .iter()
            .find(|l| l.starts_with("restart-failure: holder pid=4001 "))
            .unwrap_or_else(|| panic!("the holder was dropped: {text}"));
        assert!(
            holder.contains(" start=unobserved") && !holder.contains("registered="),
            "{holder}"
        );
        assert!(!text.contains(BIG), "{text}");
    }

    /// No named holder and budget pressure: a latest fence that named nobody, many history
    /// holders, a snapshot with many peers and the maximum of looks. The deadline, summary,
    /// fence and looks keep their lines; the holders and the snapshot take what is left, and
    /// the whole stays inside the 12-record budget the capture keeps.
    #[test]
    fn looks_and_the_fence_keep_their_room_when_holders_and_the_snapshot_press() {
        let looks = [
            look(4100, "100", Presence::Alive, "match"),
            look(4101, "200", Presence::Unknown, "stat_unreadable"),
            look(4102, "300", Presence::Departed, "no_process"),
        ];
        let peers: Vec<(String, &'static str)> = (0..9)
            .map(|i| (format!("{}", 5000 + i), "registered_peer"))
            .collect();
        let inputs_with = |log: String| Inputs {
            what: "restart_signal_after_60s",
            state: "RECOVERING/native_session_outcome_unknown",
            log: Ok(log),
            settled_events: Some(0),
            annotate: &annotate,
            snapshot: Snapshot::Seen {
                opaque: 9,
                project_peer_visible: false,
                peers: peers.clone(),
            },
            looks: &looks,
        };
        // (a) The latest fence named nobody; eight earlier holders are history.
        let mut log = String::new();
        for i in 0..8 {
            log.push_str(&fence(i, &[&format!("100{i}")], 0));
        }
        log.push_str(&fence(9, &[], 2));
        let text = render(&inputs_with(log));
        let lines = record_lines(&text);
        assert_eq!(lines.len(), MAX_RESTART_RECORDS, "{text}");
        assert!(lines[0].starts_with("restart-failure: deadline "));
        assert!(lines[1].starts_with("restart-failure: summary "));
        assert_eq!(
            lines[2],
            "restart-failure: fence state=fenced last=recheck:fenced@9 named=0 more=2 after=0"
        );
        assert!(lines[3..6]
            .iter()
            .all(|l| l.starts_with("restart-failure: look ")));
        // Four holder slots remain after the looks, the overflow line and the snapshot header.
        assert_eq!(
            holder_pids(&text),
            ["1000", "1001", "1002", "1003"],
            "{text}"
        );
        assert!(latest_pids(&text).is_empty());
        assert!(
            text.contains("restart-failure: overflow listed=4 not_listed=4 not_named=2"),
            "{text}"
        );
        assert!(
            text.contains("restart-failure: snapshot at=deadline opaque=9"),
            "{text}"
        );
        assert!(
            !text.contains("snapshot at=deadline pid="),
            "no room is left for peers: {text}"
        );
        let excerpt = failure_excerpt(&verifier_output(&text));
        for l in &lines {
            assert!(excerpt.contains(l), "{l} missing from:\n{excerpt}");
        }
        // (b) The latest fence names one holder: it takes a slot ahead of history.
        let mut log = String::new();
        for i in 0..8 {
            log.push_str(&fence(i, &[&format!("100{i}")], 0));
        }
        log.push_str(&fence(9, &["9000"], 0));
        let text = render(&inputs_with(log));
        record_lines(&text);
        assert_eq!(
            holder_pids(&text),
            ["9000", "1000", "1001", "1002"],
            "{text}"
        );
        assert_eq!(latest_pids(&text), ["9000"]);
        // (c) Little pressure: the freed room goes to the snapshot's peers, never beyond the
        // budget of twelve.
        let text = render(&inputs_with(fence(1, &["1001"], 0)));
        let lines = record_lines(&text);
        assert!(lines.len() <= MAX_RESTART_RECORDS);
        assert!(
            text.contains("snapshot at=deadline pid=5000 who=registered_peer"),
            "{text}"
        );
    }
}
