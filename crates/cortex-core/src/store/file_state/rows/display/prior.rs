use super::{Cell, Change, CoreResult, INVALID};
use crate::store::file_state::{log, rows::scan::scan_generation_through};
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

pub(super) type Prior = (String, i64, String, bool);
const RECENT: usize = 96;
const WORDS: usize = 4096;
const WINDOW: usize = 128;

#[derive(Default)]
struct Tool {
    id: Option<String>,
    announcement: bool,
}

// The tool index uses the first matching member, as SQLite does when
// legacy data contains duplicate JSON keys.
fn tool(body: &str) -> Option<Tool> {
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = Tool;

        fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
            out.write_str("display tool update")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Tool, A::Error> {
            let (mut id, mut kind, mut title) = (None, None, None);
            while let Some(key) = map.next_key::<String>()? {
                let field = match key.as_str() {
                    "toolCallId" => &mut id,
                    "sessionUpdate" => &mut kind,
                    "title" => &mut title,
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    }
                };
                if field.is_none() {
                    *field = Some(map.next_value::<serde_json::Value>()?);
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(Tool {
                id: id.and_then(|id| id.as_str().map(str::to_owned)),
                announcement: kind.as_ref().and_then(serde_json::Value::as_str)
                    == Some("tool_call")
                    && title.as_ref().is_some_and(serde_json::Value::is_string),
            })
        }
    }
    let mut de = serde_json::Deserializer::from_str(body);
    let result = de.deserialize_map(Fields).ok()?;
    de.end().ok()?;
    Some(result)
}

#[derive(Default)]
struct Call {
    newest: Option<(i64, String)>,
    first: Option<i64>,
    other: bool,
}

impl Call {
    fn insert(&mut self, seq: i64, announcement: bool, body: &str) {
        if *self.first.get_or_insert(seq) != seq {
            self.other = true;
        }
        if announcement
            && self
                .newest
                .as_ref()
                .is_none_or(|(current, _)| seq > *current)
        {
            self.newest = Some((seq, body.to_owned()));
        }
    }

    fn result(self, session: &str) -> Option<Prior> {
        self.newest
            .map(|(seq, raw)| (session.to_owned(), seq, raw, self.other))
    }
}

/// A bounded set of complete recent calls. The compact ever-seen filter
/// prevents an evicted call from reappearing as a newly observed one.
#[derive(Default)]
pub(super) struct Recent {
    seen: Vec<u64>,
    calls: VecDeque<(String, String, Call)>,
}

impl Recent {
    pub(super) fn invalidate(&mut self) {
        self.calls.clear();
    }

    fn bits(session: &str, id: &str) -> [(usize, u64); 3] {
        let mut hash = DefaultHasher::new();
        (session, id).hash(&mut hash);
        let hash = hash.finish();
        let stride = (hash >> 32) | 1;
        std::array::from_fn(|i| {
            let bit = hash.wrapping_add(i as u64 * stride) as usize & (WORDS * 64 - 1);
            (bit / 64, 1 << (bit % 64))
        })
    }

    pub(super) fn insert(&mut self, session: &str, seq: i64, body: &str, selected: bool) {
        let Some(Tool {
            id: Some(id),
            announcement,
        }) = tool(body)
        else {
            return;
        };
        let bits = Self::bits(session, &id);
        self.seen.resize(WORDS, 0);
        let known = bits.iter().all(|&(i, bit)| self.seen[i] & bit != 0);
        for (i, bit) in bits {
            self.seen[i] |= bit;
        }
        if !selected {
            return;
        }
        let existing = self
            .calls
            .iter()
            .position(|(s, call, _)| s == session && call == &id);
        let entry = existing.and_then(|i| self.calls.remove(i));
        if announcement && body.len() > 8192 {
            return;
        }
        let (_, _, mut call) = match entry {
            Some(entry) => entry,
            None if !known => (String::new(), String::new(), Call::default()),
            None => return,
        };
        call.insert(seq, announcement, body);
        self.calls.push_front((session.to_owned(), id, call));
        self.calls.truncate(RECENT);
    }

    pub(super) fn get(&self, session: &str, id: &str) -> Option<Option<Prior>> {
        if let Some((_, _, call)) = self
            .calls
            .iter()
            .find(|(s, call, _)| s == session && call == id)
        {
            return Some(
                call.newest
                    .as_ref()
                    .map(|(seq, raw)| (session.to_owned(), *seq, raw.clone(), call.other)),
            );
        }
        if self.seen.is_empty()
            || Self::bits(session, id)
                .iter()
                .any(|&(i, bit)| self.seen[i] & bit == 0)
        {
            return Some(None);
        }
        None
    }
}

pub(super) fn update<'a>(
    columns: &[String],
    row: &'a [Cell],
) -> CoreResult<(i64, &'a str, i64, &'a str)> {
    let get = |name| {
        super::column(columns, name)
            .and_then(|i| row.get(i))
            .ok_or(INVALID)
    };
    let (Cell::Integer(key), Cell::Text(session), Cell::Integer(seq), Cell::Text(raw)) = (
        get("rowid")?,
        get("session_id")?,
        get("seq")?,
        get("update_json")?,
    ) else {
        return Err(INVALID);
    };
    Ok((*key, session, *seq, raw))
}

// Activity records do not encode physical rowids. Retain the newest
// allocation keys, so a deleted tail can normally be restored without
// preserving all history keys. Refuse an unknowable allocation.
#[derive(Default)]
struct UpdateKeys {
    top: BTreeSet<i64>,
    discarded: Option<i64>,
}

impl UpdateKeys {
    fn insert(&mut self, key: i64) {
        self.top.insert(key);
        if self.top.len() > 1024 {
            self.discarded = self.top.pop_first().into_iter().chain(self.discarded).max();
        }
    }
    fn next(&self) -> CoreResult<i64> {
        let high = self.top.last().copied().unwrap_or(0).max(0);
        if self.discarded.is_some_and(|discarded| discarded > high) {
            return Err(INVALID);
        }
        high.checked_add(1).ok_or(INVALID)
    }
}

struct Search<'a> {
    root: &'a Path,
    generation: &'a str,
    checkout: &'a str,
    cursor: &'a log::Cursor,
    session: &'a str,
    id: &'a str,
}

impl Search<'_> {
    fn window(&self, lo: i64, hi: i64) -> CoreResult<Option<Call>> {
        let mut candidates = BTreeMap::<i64, (i64, bool, String)>::new();
        let mut keys = UpdateKeys::default();
        let mut overflow = false;
        let mut bytes = 0;
        scan_generation_through(
            self.root,
            self.generation,
            self.checkout,
            self.cursor,
            |change| {
                if matches!(change, Change::Reset) {
                    candidates.clear();
                    keys = UpdateKeys::default();
                    bytes = 0;
                    overflow = false;
                    return Ok(());
                }
                if overflow {
                    return Ok(());
                }
                let candidate = |session: &str, seq, raw: &str| {
                    if session != self.session || !(lo..=hi).contains(&seq) {
                        return None;
                    }
                    tool(raw).filter(|tool| tool.id.as_deref() == Some(self.id))
                };
                match change {
                    Change::Row {
                        table: "host_updates",
                        columns,
                        row,
                    } => {
                        let (key, session, seq, raw) = update(columns, row)?;
                        keys.insert(key);
                        if let Some(tool) = candidate(session, seq, raw) {
                            add_candidate(
                                &mut candidates,
                                &mut bytes,
                                &mut overflow,
                                key,
                                seq,
                                tool.announcement,
                                raw,
                            );
                        }
                    }
                    Change::Delta {
                        table: "host_updates",
                        columns,
                        touched,
                        rows,
                    } => {
                        for key in touched {
                            let [Cell::Integer(key)] = key.as_slice() else {
                                return Err(INVALID);
                            };
                            keys.top.remove(key);
                            if let Some((_, _, raw)) = candidates.remove(key) {
                                bytes -= raw.len();
                            }
                        }
                        for row in rows {
                            let (key, session, seq, raw) = update(columns, row)?;
                            keys.insert(key);
                            if let Some(tool) = candidate(session, seq, raw) {
                                add_candidate(
                                    &mut candidates,
                                    &mut bytes,
                                    &mut overflow,
                                    key,
                                    seq,
                                    tool.announcement,
                                    raw,
                                );
                            }
                        }
                    }
                    Change::Activity(activity) => {
                        for row in &activity.rows {
                            let key = keys.next()?;
                            keys.insert(key);
                            if let Some(tool) = candidate(&row.session, row.seq, &row.body) {
                                add_candidate(
                                    &mut candidates,
                                    &mut bytes,
                                    &mut overflow,
                                    key,
                                    row.seq,
                                    tool.announcement,
                                    &row.body,
                                );
                            }
                        }
                    }
                    _ => {}
                }
                Ok(())
            },
        )?;
        if overflow {
            return Ok(None);
        }
        let mut result = Call::default();
        for (seq, announcement, body) in candidates.into_values() {
            result.insert(seq, announcement, &body);
        }
        Ok(Some(result))
    }

    fn exact(&self, high: i64) -> CoreResult<Option<Prior>> {
        let mut remaining = vec![(i64::MIN, high)];
        let mut call = Call::default();
        while let Some((lo, hi)) = remaining.pop() {
            let Some(found) = self.window(lo, hi)? else {
                if lo == hi {
                    return Err(INVALID);
                }
                let mid = ((lo as i128 + hi as i128).div_euclid(2)) as i64;
                remaining.push((lo, mid));
                remaining.push((mid + 1, hi));
                continue;
            };
            if let Some(first) = found.first {
                if *call.first.get_or_insert(first) != first || found.other {
                    call.other = true;
                }
            }
            if call.newest.is_none() {
                call.newest = found.newest;
            }
            if call.newest.is_some() && call.other {
                break;
            }
        }
        Ok(call.result(self.session))
    }
}

pub(super) fn exact(
    root: &Path,
    generation: &str,
    checkout: &str,
    cursor: &log::Cursor,
    session: &str,
    id: &str,
    high: i64,
) -> CoreResult<Option<Prior>> {
    Search {
        root,
        generation,
        checkout,
        cursor,
        session,
        id,
    }
    .exact(high)
}

fn add_candidate(
    candidates: &mut BTreeMap<i64, (i64, bool, String)>,
    bytes: &mut usize,
    overflow: &mut bool,
    key: i64,
    seq: i64,
    announcement: bool,
    body: &str,
) {
    let body = if announcement { body } else { "" };
    if *overflow
        || candidates.len() >= WINDOW
        || !candidates.is_empty() && *bytes + body.len() > 2 * 1024 * 1024
    {
        *overflow = true;
        return;
    }
    *bytes += body.len();
    candidates.insert(key, (seq, announcement, body.to_owned()));
}
