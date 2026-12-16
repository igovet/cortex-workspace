//! Command receipt and recovery evidence lookups in one committed view.

use super::{binding::Binding, column, scan_changes, Cell, Change, Record};
use crate::lifecycle::{transition::worker_retry::command_record, waits::CommandReceipt};
use crate::store::{
    file_state::{self, log},
    Store,
};
use crate::{CoreError, CoreResult};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const CACHED_LOOKUPS: usize = 8;
const CACHED_MATCHES: usize = 64;
const CACHED_RECEIPT_BYTES: usize = 512 * 1024;

// Decode identity before retaining output or normalizing the receipt. Duplicate
// identity keys are rejected so a JSON parser cannot hide an ambiguous binding.
#[derive(Default, Deserialize)]
#[serde(default)]
struct ReceiptIdentity {
    tool_call_ref: Value,
    checkout: Value,
    reply: Option<ReplyIdentity>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReplyIdentity {
    #[serde(rename = "structuredContent")]
    content: Option<ContentIdentity>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ContentIdentity {
    tool_call_ref: Value,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RecoveryIdentity {
    #[serde(rename = "ref")]
    reference: Value,
    handle_state: Value,
    process_identity: Value,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FinishEvent {
    receipt: Option<FinishReceipt>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FinishReceipt {
    tool_call_ref: Value,
    request_key: Value,
    channel_id: Value,
    operation: Value,
    observation: Value,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ExitIdentity {
    tool_call_ref: Value,
}

struct Fields<'a>(&'a [String], &'a [Cell]);

impl Fields<'_> {
    fn get(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|index| self.1.get(index))
            .ok_or(INVALID)
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        match self.get(name)? {
            Cell::Text(value) => Ok(value),
            _ => Err(INVALID),
        }
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.get(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

struct Candidate {
    request_key: String,
    operation: String,
    raw: String,
}

struct ExitRequest {
    actor: String,
    key: String,
    operation: String,
}

/// A durable finish may establish that the command ended without an exit code.
#[derive(Debug, PartialEq, Eq)]
pub enum FileRecordedExit {
    Legacy,
    Missing,
    Finished(Option<i64>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupKind {
    Reference,
    Request,
    Recovery,
    Exit,
}

struct Lookup {
    kind: LookupKind,
    task: String,
    channel: String,
    reference: String,
    cursor: log::Cursor,
    binding: Binding,
    receipts: HashMap<i64, Candidate>,
    recovered: HashSet<i64>,
    processes: BTreeMap<i64, (usize, Value)>,
    exit_requests: HashMap<i64, ExitRequest>,
    finishes: BTreeMap<i64, (usize, FinishReceipt)>,
}

impl Lookup {
    fn new(task: &str, channel: &str, reference: &str, kind: LookupKind) -> Self {
        Self {
            kind,
            task: task.to_owned(),
            channel: channel.to_owned(),
            reference: reference.to_owned(),
            cursor: log::Cursor::default(),
            binding: Binding::default(),
            receipts: HashMap::new(),
            recovered: HashSet::new(),
            processes: BTreeMap::new(),
            exit_requests: HashMap::new(),
            finishes: BTreeMap::new(),
        }
    }

    fn cacheable(&self) -> bool {
        self.receipts.len()
            + self.recovered.len()
            + self.processes.len()
            + self.exit_requests.len()
            + self.finishes.len()
            <= CACHED_MATCHES
            && self
                .receipts
                .values()
                .map(|row| row.raw.len())
                .chain(self.processes.values().map(|(bytes, _)| *bytes))
                .chain(self.finishes.values().map(|(bytes, _)| *bytes))
                .chain(
                    self.exit_requests
                        .values()
                        .map(|row| row.actor.len() + row.key.len() + row.operation.len()),
                )
                .sum::<usize>()
                <= CACHED_RECEIPT_BYTES
    }

    fn observe(&mut self, table: &str, row: Fields<'_>) -> CoreResult<()> {
        match table {
            "runtime_requests"
                if self.kind == LookupKind::Exit && row.text("task_id")? == self.task =>
            {
                let operation = row.text("operation")?;
                if matches!(operation, "command_run" | "outside_command" | "project_git")
                    && serde_json::from_str::<ExitIdentity>(row.text("result_json")?)?
                        .tool_call_ref
                        == self.reference
                {
                    let request = ExitRequest {
                        actor: row.text("actor")?.to_owned(),
                        key: row.text("request_key")?.to_owned(),
                        operation: operation.to_owned(),
                    };
                    if self
                        .exit_requests
                        .insert(row.integer("rowid")?, request)
                        .is_some()
                    {
                        return Err(INVALID);
                    }
                }
            }
            "runtime_events"
                if self.kind == LookupKind::Exit
                    && row.text("task_id")? == self.task
                    && row.text("type")? == "NATIVE_COMMAND_FINISHED" =>
            {
                let raw = row.text("payload_json")?;
                let event: FinishEvent = serde_json::from_str(raw)?;
                if let Some(receipt) = event
                    .receipt
                    .filter(|receipt| receipt.tool_call_ref == self.reference)
                {
                    if self
                        .finishes
                        .insert(row.integer("id")?, (raw.len(), receipt))
                        .is_some()
                    {
                        return Err(INVALID);
                    }
                }
            }
            "runtime_requests"
                if self.kind != LookupKind::Recovery
                    && row.text("task_id")? == self.task
                    && row.text("actor")? == self.channel =>
            {
                let operation = row.text("operation")?;
                if self.kind == LookupKind::Request && row.text("request_key")? != self.reference {
                    return Ok(());
                }
                if !matches!(operation, "command_run" | "outside_command" | "project_git") {
                    return Ok(());
                }
                let raw = row.text("result_json")?;
                let identity: ReceiptIdentity = serde_json::from_str(raw)?;
                if operation == "project_git" && !identity.checkout.is_object() {
                    return Ok(());
                }
                if self.kind != LookupKind::Request
                    && identity.tool_call_ref != self.reference
                    && (operation != "outside_command"
                        || !identity
                            .reply
                            .and_then(|reply| reply.content)
                            .is_some_and(|content| content.tool_call_ref == self.reference))
                {
                    return Ok(());
                }
                let receipt = Candidate {
                    request_key: row.text("request_key")?.to_owned(),
                    operation: operation.to_owned(),
                    raw: raw.to_owned(),
                };
                if self
                    .receipts
                    .insert(row.integer("rowid")?, receipt)
                    .is_some()
                {
                    return Err(INVALID);
                }
            }
            "runtime_events"
                if self.kind == LookupKind::Recovery
                    && row.text("task_id")? == self.task
                    && row.text("type")? == "NATIVE_COMMAND_PROCESS" =>
            {
                let raw = row.text("payload_json")?;
                let event: RecoveryIdentity = serde_json::from_str(raw)?;
                if event.reference == self.reference
                    && self
                        .processes
                        .insert(row.integer("id")?, (raw.len(), event.process_identity))
                        .is_some()
                {
                    return Err(INVALID);
                }
            }
            "runtime_events"
                if matches!(self.kind, LookupKind::Reference | LookupKind::Recovery)
                    && row.text("task_id")? == self.task
                    && row.text("type")? == "NATIVE_COMMAND_RECOVERED" =>
            {
                let event: RecoveryIdentity = serde_json::from_str(row.text("payload_json")?)?;
                if event.reference == self.reference
                    && event.handle_state == "unknown"
                    && !self.recovered.insert(row.integer("id")?)
                {
                    return Err(INVALID);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn touch(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        if matches!(table, "runtime_requests" | "runtime_events") {
            for key in touched {
                let [Cell::Integer(key)] = key.as_slice() else {
                    return Err(INVALID);
                };
                if table == "runtime_requests" {
                    self.receipts.remove(key);
                    self.exit_requests.remove(key);
                } else {
                    self.recovered.remove(key);
                    self.processes.remove(key);
                    self.finishes.remove(key);
                }
            }
        }
        Ok(())
    }

    fn receipt(&self) -> CoreResult<Option<CommandReceipt>> {
        if self.receipts.len() != 1 {
            return Ok(None);
        }
        let row = self.receipts.values().next().ok_or(INVALID)?;
        // Count identities before validating the selected receipt, as the
        // transactional reader does. A malformed duplicate fails ambiguity.
        let record = command_record(&row.operation, serde_json::from_str(&row.raw)?);
        Ok(record
            .filter(|record| record["tool_call_ref"] == self.reference)
            .map(|record| CommandReceipt {
                request_key: row.request_key.clone(),
                operation: row.operation.clone(),
                record,
            }))
    }

    fn recorded_exit(&self, actor: &str, key: &str) -> CoreResult<FileRecordedExit> {
        let Some((_, (_, finish))) = self.finishes.first_key_value() else {
            return Ok(FileRecordedExit::Missing);
        };
        let unknown = CoreError::Refused("command_outcome_unknown");
        if self.finishes.len() != 1
            || self.exit_requests.len() != 1
            || (!finish.request_key.is_null() && finish.request_key != key)
            || (!finish.channel_id.is_null() && finish.channel_id != actor)
        {
            return Err(unknown);
        }
        let request = self.exit_requests.values().next().ok_or(INVALID)?;
        if request.actor != actor
            || request.key != key
            || (!finish.operation.is_null() && finish.operation != request.operation.as_str())
        {
            return Err(unknown);
        }
        let code = match &finish.observation["exit_code"] {
            Value::Null => None,
            Value::Bool(code) => Some(i64::from(*code)),
            code => Some(
                code.as_i64()
                    .ok_or(CoreError::Refused("storage_unavailable"))?,
            ),
        };
        Ok(FileRecordedExit::Finished(code))
    }

    fn refresh(&mut self, root: &Path, generation: &str, checkout: &str) -> CoreResult<()> {
        // Keep the accepted binding and cursor separate from the visitor until
        // the committed tail has passed validation. A failed lookup is dropped.
        let mut binding = std::mem::take(&mut self.binding);
        let cursor = std::mem::take(&mut self.cursor);
        let mut binding_dirty = false;
        let next = scan_changes(root, generation, &cursor, &mut binding, |change| {
            match change {
                Change::Reset => {
                    self.receipts.clear();
                    self.recovered.clear();
                    self.processes.clear();
                    self.exit_requests.clear();
                    self.finishes.clear();
                    binding_dirty = true;
                }
                Change::Row {
                    table,
                    columns,
                    row,
                } => self.observe(table, Fields(columns, row))?,
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                } => {
                    binding_dirty |= matches!(table, "tasks" | "workspace_checkout_roots")
                        && (!touched.is_empty() || !rows.is_empty());
                    self.touch(table, touched)?;
                    for row in rows {
                        self.observe(table, Fields(columns, row))?;
                    }
                }
                Change::Sequences(_) | Change::Activity(_) => {}
            }
            Ok(())
        })?;
        if binding_dirty {
            binding.validate(checkout)?;
        }
        self.binding = binding;
        self.cursor = cursor;
        match next {
            Some(next) => self.cursor.advance(next),
            None if self.cursor.position().0 == 0 => {
                return Err(CoreError::Refused("file_state_log_corrupt"));
            }
            None => {}
        }
        Ok(())
    }
}

/// Bounded cache of exact command lookups. Each cached command validates and
/// reads only the committed changes since its own verified cursor.
#[derive(Clone, Default)]
pub(in crate::store) struct CommandReader(Arc<Mutex<Lookups>>);

#[derive(Default)]
struct Lookups {
    generation: Option<(PathBuf, String, String)>,
    lookups: VecDeque<Lookup>,
}

impl Lookups {
    fn read<T>(
        &mut self,
        root: &Path,
        generation: &str,
        checkout: &str,
        task: &str,
        channel: &str,
        reference: &str,
        kind: LookupKind,
        select: impl FnOnce(&Lookup) -> CoreResult<T>,
    ) -> CoreResult<T> {
        if !self.generation.as_ref().is_some_and(|(path, id, project)| {
            path == root && id == generation && project == checkout
        }) {
            self.lookups.clear();
            self.generation = Some((root.to_owned(), generation.to_owned(), checkout.to_owned()));
        }
        let index = self.lookups.iter().position(|lookup| {
            lookup.kind == kind
                && lookup.task == task
                && lookup.channel == channel
                && lookup.reference == reference
        });
        let mut lookup = index
            .and_then(|index| self.lookups.remove(index))
            .unwrap_or_else(|| Lookup::new(task, channel, reference, kind));
        lookup.refresh(root, generation, checkout)?;
        let result = select(&lookup)?;
        if lookup.cacheable() {
            if self.lookups.len() == CACHED_LOOKUPS {
                self.lookups.pop_front();
            }
            self.lookups.push_back(lookup);
        }
        Ok(result)
    }
}

impl Store {
    /// Resolve a finish and its request from the same committed generation.
    pub fn file_recorded_exit(
        &self,
        task: &str,
        actor: &str,
        key: &str,
        reference: &str,
    ) -> CoreResult<FileRecordedExit> {
        if self.file_state.is_none() {
            return Ok(FileRecordedExit::Legacy);
        }
        // The reference must identify exactly one request across all channels.
        self.lookup_command(task, "", reference, LookupKind::Exit, |lookup| {
            lookup.recorded_exit(actor, key)
        })
    }

    /// Outer None is a legacy store. A later observation without a valid
    /// identity supersedes earlier observations, even for the same handle.
    pub fn file_command_process(
        &self,
        task: &str,
        reference: &str,
    ) -> CoreResult<Option<Option<Value>>> {
        if self.file_state.is_none() {
            return Ok(None);
        }
        self.lookup_command(task, "", reference, LookupKind::Recovery, |lookup| {
            Ok(Some(lookup.processes.last_key_value().and_then(
                |(_, (_, identity))| identity.is_object().then(|| identity.clone()),
            )))
        })
    }

    pub fn command_recovered_unknown(&self, task: &str, reference: &str) -> CoreResult<bool> {
        if self.file_state.is_none() {
            return self.read(|db| {
                crate::lifecycle::waits::recovered_command_outcome(
                    db,
                    task,
                    reference,
                    "command_run",
                )
                .map(|outcome| outcome.is_some())
            });
        }
        self.lookup_command(task, "", reference, LookupKind::Recovery, |lookup| {
            Ok(!lookup.recovered.is_empty())
        })
    }

    pub(in crate::store) fn read_command_files(
        &self,
        task: &str,
        channel: &str,
        reference: &str,
    ) -> CoreResult<(Option<CommandReceipt>, bool)> {
        self.lookup_command(task, channel, reference, LookupKind::Reference, |lookup| {
            Ok((lookup.receipt()?, !lookup.recovered.is_empty()))
        })
    }

    /// Recovery identifies the command by the original request key, which is
    /// distinct from the tool reference and may predate its allocation.
    pub fn command_by_request(
        &self,
        task: &str,
        actor: &str,
        key: &str,
    ) -> CoreResult<Option<(String, String)>> {
        if self.file_state.is_none() {
            use rusqlite::OptionalExtension;
            return self.read(|db| Ok(db.query_row(
                "SELECT operation,result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?
                 AND operation IN ('command_run','outside_command','project_git')
                 AND (operation!='project_git' OR json_type(result_json,'$.checkout')='object')",
                (task, actor, key), |row| Ok((row.get(0)?, row.get(1)?))).optional()?));
        }
        self.lookup_command(task, actor, key, LookupKind::Request, |lookup| {
            if lookup.receipts.len() > 1 {
                return Err(INVALID);
            }
            Ok(lookup
                .receipts
                .values()
                .next()
                .map(|row| (row.operation.clone(), row.raw.clone())))
        })
    }

    fn lookup_command<T>(
        &self,
        task: &str,
        channel: &str,
        reference: &str,
        kind: LookupKind,
        select: impl FnOnce(&Lookup) -> CoreResult<T>,
    ) -> CoreResult<T> {
        let _access = self.access()?;
        let state = self.file_state.as_ref().ok_or(INVALID)?;
        let (shared, generation) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (
                replica.shared.clone(),
                file_state::generation(&replica.selector)?,
            )
        };
        let checkout = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .map(|position| {
                position
                    .commands
                    .get_or_insert_with(CommandReader::default)
                    .clone()
            })
            .unwrap_or_default();
        let mut lookups = reader
            .0
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        lookups.read(
            &self.key.directory(),
            &generation,
            checkout,
            task,
            channel,
            reference,
            kind,
            select,
        )
    }
}
