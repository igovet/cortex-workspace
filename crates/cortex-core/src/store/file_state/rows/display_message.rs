//! Previous message identity from committed transcript and turn events.
use super::{column, live::REBUILD_TAILS, Cell, Change, Record};
use crate::{CoreError, CoreResult};
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

#[derive(Default)]
pub(super) struct DisplayMessages {
    transcript: Latest<Transcript>,
    settled: Latest<String>,
    unsupported_settlement: HashSet<i64>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Transcript {
    seq: i64,
    agent: bool,
    message_id: Option<String>,
    created: String,
}

impl DisplayMessages {
    pub(super) fn rebuilding() -> Self {
        Self {
            transcript: Latest::Rebuild(BTreeMap::new()),
            settled: Latest::Rebuild(BTreeMap::new()),
            ..Self::default()
        }
    }

    pub(super) fn compact(&mut self) {
        self.transcript.compact();
        self.settled.compact();
    }

    pub(super) fn previous(
        &self,
        channel: &str,
        session: &str,
        seq: i64,
    ) -> CoreResult<Option<String>> {
        let Some(row) = self.transcript.get(session) else {
            return Ok(None);
        };
        if row.seq != seq || !row.agent {
            return Ok(None);
        }
        if !self.unsupported_settlement.is_empty() {
            return Err(CoreError::Refused("unsupported_display_settlement"));
        }
        if self
            .settled
            .get(channel)
            .is_some_and(|at| at >= &row.created)
        {
            return Ok(None);
        }
        Ok(row.message_id.clone())
    }

    pub(super) fn observe(
        &mut self,
        task: &str,
        change: &Change<'_>,
        transcript_key: i64,
    ) -> CoreResult<()> {
        match *change {
            Change::Reset => {
                *self = if matches!(self.transcript, Latest::Rebuild(_)) {
                    Self::rebuilding()
                } else {
                    Self::default()
                };
            }
            Change::Row {
                table,
                columns,
                row,
            } => self.insert(task, table, columns, row)?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                for key in touched {
                    self.remove(table, key)?;
                }
                for row in rows {
                    self.insert(task, table, columns, row)?;
                }
            }
            Change::Sequences(_) => {}
            Change::Activity(activity) => {
                let mut key = transcript_key;
                for row in &activity.transcript {
                    key = key.checked_add(1).ok_or(INVALID)?;
                    self.transcript.insert(
                        &row.session,
                        key,
                        Transcript {
                            seq: row.seq,
                            agent: row.kind == "agent_message",
                            message_id: row.message_id.clone(),
                            created: row.created.clone(),
                        },
                    )?;
                }
            }
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, key: &Record) -> CoreResult<()> {
        if !matches!(table, "host_transcript" | "runtime_events") {
            return Ok(());
        }
        let [Cell::Integer(key)] = key.as_slice() else {
            return Err(INVALID);
        };
        match table {
            "host_transcript" => self.transcript.remove(*key),
            _ => {
                self.unsupported_settlement.remove(key);
                self.settled.remove(*key)
            }
        }
    }

    fn insert(
        &mut self,
        task: &str,
        table: &str,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        if !matches!(table, "host_transcript" | "runtime_events") {
            return Ok(());
        }
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        let text = |name| match field(name)? {
            Cell::Text(text) => Ok(text.as_str()),
            _ => Err(INVALID),
        };
        let number = |name| match field(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        };
        match table {
            "host_transcript" => {
                let key = number("id")?;
                self.transcript.insert(
                    text("session_id")?,
                    key,
                    Transcript {
                        seq: number("seq")?,
                        agent: text("kind")? == "agent_message",
                        message_id: match field("message_id")? {
                            Cell::Null => None,
                            Cell::Text(value) => Some(value.clone()),
                            _ => return Err(INVALID),
                        },
                        created: text("created_at")?.to_owned(),
                    },
                )
            }
            _ if text("task_id")? == task && text("type")? == "NATIVE_TURN_SETTLED" => {
                let key = number("id")?;
                match settlement_channel(text("payload_json")?) {
                    Ok(Some(channel)) => {
                        self.settled
                            .insert(&channel, key, text("created_at")?.to_owned())?
                    }
                    Ok(None) => {}
                    Err(()) => {
                        self.unsupported_settlement.insert(key);
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn settlement_channel(raw: &str) -> Result<Option<String>, ()> {
    let mut json = serde_json::Deserializer::from_str(raw);
    if !raw.trim_start().starts_with('{') {
        IgnoredAny::deserialize(&mut json).map_err(|_| ())?;
        json.end().map_err(|_| ())?;
        return Ok(None);
    }

    struct SettlementChannel;
    impl<'de> Visitor<'de> for SettlementChannel {
        type Value = Option<serde_json::Value>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a settlement event object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
            let mut first = None;
            while let Some(key) = fields.next_key::<String>()? {
                // SQLite uses the first matching label. Escaped labels are
                // compared after unescaping, up to their first NUL.
                if first.is_none() && key.split('\0').next() == Some("channel_id") {
                    first = Some(fields.next_value()?);
                } else {
                    fields.next_value::<IgnoredAny>()?;
                }
            }
            Ok(first)
        }
    }

    let channel = json.deserialize_map(SettlementChannel).map_err(|_| ())?;
    json.end().map_err(|_| ())?;
    match channel {
        Some(serde_json::Value::String(channel)) => Ok(Some(channel)),
        // SQLite returns arrays and objects as compact JSON text, preserving
        // spellings that serde_json::Value cannot reproduce.
        Some(serde_json::Value::Array(_) | serde_json::Value::Object(_)) => Err(()),
        _ => Ok(None),
    }
}

// Keep winners only during normal replay. An edit that can remove a winner
// triggers the same bounded-lifetime rebuild used for history positions.
enum Latest<T> {
    Compact {
        rows: HashMap<String, (i64, T)>,
        keys: HashSet<i64>,
    },
    Rebuild(BTreeMap<i64, (String, T)>),
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Self::Compact {
            rows: HashMap::new(),
            keys: HashSet::new(),
        }
    }
}

impl<T: Ord> Latest<T> {
    fn insert(&mut self, group: &str, key: i64, row: T) -> CoreResult<()> {
        match self {
            Self::Compact { rows, keys } => {
                if let Some((prior_key, prior)) = rows.get_mut(group) {
                    if row > *prior {
                        keys.remove(prior_key);
                        *prior_key = key;
                        *prior = row;
                        keys.insert(key);
                    }
                } else {
                    rows.insert(group.to_owned(), (key, row));
                    keys.insert(key);
                }
            }
            Self::Rebuild(rows) => {
                if rows.insert(key, (group.to_owned(), row)).is_some() {
                    return Err(INVALID);
                }
            }
        }
        Ok(())
    }

    fn remove(&mut self, key: i64) -> CoreResult<()> {
        match self {
            Self::Compact { keys, .. } if keys.contains(&key) => {
                Err(CoreError::Refused(REBUILD_TAILS))
            }
            Self::Compact { .. } => Ok(()),
            Self::Rebuild(rows) => {
                rows.remove(&key);
                Ok(())
            }
        }
    }

    fn get(&self, group: &str) -> Option<&T> {
        match self {
            Self::Compact { rows, .. } => rows.get(group).map(|(_, row)| row),
            Self::Rebuild(rows) => rows
                .values()
                .filter(|(candidate, _)| candidate == group)
                .map(|(_, row)| row)
                .max(),
        }
    }

    fn compact(&mut self) {
        if matches!(self, Self::Compact { .. }) {
            return;
        }
        if let Self::Rebuild(rows) = std::mem::take(self) {
            for (key, (group, row)) in rows {
                // Inserting into the compact representation cannot fail.
                let _ = self.insert(&group, key, row);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_event_uses_the_first_decoded_channel_label() {
        for payload in [
            r#"{"channel_id":"owner","channel_id":"other"}"#,
            r#"{"channel\u005fid":"own\u0065r","channel_id":"other"}"#,
            r#"{"channel_id\u0000suffix":"owner","channel_id":"other"}"#,
            r#"{"checkpoint":{"channel_id":"other"},"channel_id":"owner","detail":"\u2603"}"#,
        ] {
            assert_eq!(settlement_channel(payload), Ok(Some("owner".to_owned())));
        }

        for payload in [
            r#"{"channel_id":null,"channel_id":"other"}"#,
            r#"{"channel_id":17,"channel_id":"other"}"#,
            r#"{"channel_id":false,"channel_id":"other"}"#,
            r#"[{"channel_id":"other"}]"#,
            r#""legacy checkpoint""#,
            r#"{"checkpoint":{"channel_id":"other"}}"#,
        ] {
            assert_eq!(settlement_channel(payload), Ok(None));
        }

        for payload in [
            r#"{"channel_id":{"name":"other"}}"#,
            r#"{"channel_id":[1e+1]}"#,
            r#"{"channel_id":"other"} garbage"#,
            "{channel_id:'other'}",
        ] {
            assert_eq!(settlement_channel(payload), Err(()));
        }
    }

    #[test]
    fn escaped_historical_settlement_breaks_only_its_channel_at_the_turn_boundary() {
        let mut messages = DisplayMessages::default();
        messages
            .transcript
            .insert(
                "display",
                1,
                Transcript {
                    seq: 3,
                    agent: true,
                    message_id: Some("initial".to_owned()),
                    created: "2026-12-16T00:00:00Z".to_owned(),
                },
            )
            .unwrap();
        let columns = ["id", "task_id", "type", "payload_json", "created_at"].map(String::from);
        messages
            .insert(
                "task",
                "runtime_events",
                &columns,
                &[
                    Cell::Integer(1),
                    Cell::Text("task".to_owned()),
                    Cell::Text("NATIVE_TURN_SETTLED".to_owned()),
                    Cell::Text(r#"{"channel\u005fid":"owner","channel_id":"other"}"#.to_owned()),
                    Cell::Text("2026-12-16T00:00:00Z".to_owned()),
                ],
            )
            .unwrap();
        assert_eq!(messages.previous("owner", "display", 3).unwrap(), None);
        assert_eq!(
            messages.previous("other", "display", 3).unwrap(),
            Some("initial".to_owned())
        );
    }
}
