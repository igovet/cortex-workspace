//! Read a single draft's materialized status without building a catalog.

use super::{column, refuse, scan_generation, Cell, Change, CoreError, CoreResult, Record};
use std::path::Path;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

struct RowMatch<'a> {
    table: &'static str,
    capture_key: &'static str,
    filters: &'a [(&'static str, &'a str)],
    fields: &'static [&'static str],
    matched: Option<(i64, Record)>,
}

impl RowMatch<'_> {
    fn observe(&mut self, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        for &(name, expected) in self.filters {
            let Cell::Text(value) = field(name)? else {
                return Err(INVALID);
            };
            if value != expected {
                return Ok(());
            }
        }
        let Cell::Integer(capture) = field(self.capture_key)? else {
            return Err(INVALID);
        };
        if self.matched.is_some() {
            return Err(INVALID);
        }
        let fields = self
            .fields
            .iter()
            .map(|name| field(name).cloned())
            .collect::<CoreResult<Record>>()?;
        self.matched = Some((*capture, fields));
        Ok(())
    }

    fn remove_touched(&mut self, touched: &[Record]) -> CoreResult<()> {
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            if self.matched.as_ref().is_some_and(|(id, _)| id == key) {
                self.matched = None;
            }
        }
        Ok(())
    }
}

/// Check the draft and its optional owner command in one committed view.
/// The caller pins the selected generation and any pending command during
/// this read. Some(true) is a draft, Some(false) is a task with an
/// execution and None means neither a draft nor an execution was found.
pub(in crate::store) fn materialized_draft(
    root: &Path,
    generation: &str,
    checkout: &str,
    task_id: &str,
    pending: Option<(&str, &str, &str, &str)>,
) -> CoreResult<Option<bool>> {
    let project_filters = [("project_root", checkout)];
    let task_filters = [("task_id", task_id)];
    let mut lookups = vec![
        RowMatch {
            table: "workspace_projects",
            capture_key: "rowid",
            filters: &project_filters,
            fields: &["project_id", "activated_by"],
            matched: None,
        },
        RowMatch {
            table: "workspace_tasks",
            capture_key: "sequence",
            filters: &task_filters,
            fields: &["project_id", "execution_id"],
            matched: None,
        },
    ];
    let receipt_filters;
    if let Some((project, actor, request, _)) = pending {
        receipt_filters = [
            ("project_id", project),
            ("actor_id", actor),
            ("request_id", request),
            ("operation", "tasks.create"),
        ];
        lookups.push(RowMatch {
            table: "workspace_requests",
            capture_key: "rowid",
            filters: &receipt_filters,
            fields: &["receipt_json"],
            matched: None,
        });
    }
    scan_generation(root, generation, checkout, |change| {
        match change {
            Change::Reset => {
                for lookup in &mut lookups {
                    lookup.matched = None;
                }
            }
            Change::Row {
                table,
                columns,
                row,
            } => {
                if let Some(lookup) = lookups.iter_mut().find(|lookup| lookup.table == table) {
                    lookup.observe(columns, row)?;
                }
            }
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                if let Some(lookup) = lookups.iter_mut().find(|lookup| lookup.table == table) {
                    lookup.remove_touched(touched)?;
                    for row in rows {
                        lookup.observe(columns, row)?;
                    }
                }
            }
            // Activity bumps versions without changing the selected fields.
            Change::Activity(_) | Change::Sequences(_) => {}
        }
        Ok(())
    })?;

    let mut lookups = lookups
        .into_iter()
        .map(|lookup| lookup.matched.map(|(_, row)| row));
    let project = lookups
        .next()
        .flatten()
        .ok_or(CoreError::Refused("project_binding_unobserved"))?;
    let [Cell::Text(project), Cell::Text(actor)] = project.as_slice() else {
        return Err(INVALID);
    };
    let pending = pending.filter(|(p, a, _, _)| *p == project.as_str() && *a == actor.as_str());
    if let Some(task) = lookups.next().flatten() {
        let [Cell::Text(owner), execution] = task.as_slice() else {
            return Err(INVALID);
        };
        if owner == project {
            return match execution {
                Cell::Null => Ok(Some(true)),
                Cell::Text(_) => Ok(Some(false)),
                _ => Err(INVALID),
            };
        }
        if pending.is_some() {
            return refuse("unauthorized");
        }
    }
    let Some((_, _, _, created)) = pending else {
        return Ok(None);
    };
    if let Some(receipt) = lookups.next().flatten() {
        let [Cell::Text(receipt)] = receipt.as_slice() else {
            return Err(INVALID);
        };
        let receipt: serde_json::Value = serde_json::from_str(receipt)?;
        if receipt["target"] != task_id
            || receipt["recordedAt"] != created
            || receipt["outcome"] != "recorded"
        {
            return refuse("invalid_owner_command");
        }
        return Ok(None);
    }
    Ok(Some(true))
}

/// Suppress commands whose create receipts remain after task purge.
pub(super) fn unsettled_drafts(
    root: &Path,
    generation: &str,
    logical_root: &str,
    tip: &crate::store::file_state::log::Cursor,
    project: &str,
    actor: &str,
    drafts: Vec<crate::store::owner_commands::DraftDisplay>,
) -> CoreResult<Vec<crate::store::owner_commands::DraftDisplay>> {
    use crate::store::owner_commands::validate_draft_receipt;
    use std::collections::{HashMap, HashSet};

    if drafts.is_empty() {
        return Ok(drafts);
    }
    let wanted: HashSet<_> = drafts
        .iter()
        .map(|draft| draft.request_id.as_str())
        .collect();
    let mut receipts = HashMap::<i64, (String, String)>::new();
    let observe = |columns: &[String], row: &[Cell]| -> CoreResult<Option<_>> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        let Cell::Text(request) = field("request_id")? else {
            return Err(INVALID);
        };
        if !wanted.contains(request.as_str())
            || !matches!(field("project_id")?, Cell::Text(id) if id == project)
            || !matches!(field("actor_id")?, Cell::Text(id) if id == actor)
            || !matches!(field("operation")?, Cell::Text(op) if op == "tasks.create")
        {
            return Ok(None);
        }
        let (Cell::Integer(key), Cell::Text(receipt)) = (field("rowid")?, field("receipt_json")?)
        else {
            return Err(INVALID);
        };
        Ok(Some((*key, (request.clone(), receipt.clone()))))
    };
    super::scan::scan_generation_through(root, generation, logical_root, tip, |change| {
        match change {
            Change::Reset => receipts.clear(),
            Change::Row {
                table: "workspace_requests",
                columns,
                row,
            } => {
                if let Some((key, receipt)) = observe(columns, row)? {
                    receipts.insert(key, receipt);
                }
            }
            Change::Delta {
                table: "workspace_requests",
                columns,
                touched,
                rows,
            } => {
                for key in touched {
                    let [Cell::Integer(key)] = key.as_slice() else {
                        return Err(INVALID);
                    };
                    receipts.remove(key);
                }
                for row in rows {
                    if let Some((key, receipt)) = observe(columns, row)? {
                        receipts.insert(key, receipt);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    let mut settled = HashMap::new();
    for (request, receipt) in receipts.into_values() {
        if settled.insert(request, receipt).is_some() {
            return Err(INVALID);
        }
    }
    let mut pending = Vec::new();
    for draft in drafts {
        if let Some(receipt) = settled.get(&draft.request_id) {
            validate_draft_receipt(&draft, receipt)?;
        } else {
            pending.push(draft);
        }
    }
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::file_state::log;

    #[test]
    fn materialized_status_follows_capture_keys_and_settled_receipts() -> CoreResult<()> {
        let root = crate::store::journal::tests::Scratch::new();
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let snapshot = br#"{"snapshot":true,"tables":[{"name":"workspace_projects","columns":["rowid","project_id","project_root","activated_by"],"touched":[],"rows":[[{"integer":2},{"text":"p"},{"text":"/test"},{"text":"a"}]]},{"name":"workspace_tasks","columns":["sequence","task_id","project_id","execution_id"],"touched":[],"rows":[[{"integer":7},{"text":"t"},{"text":"p"},"null"]]}],"sequences":null}"#;
        let start = br#"{"snapshot":false,"tables":[{"name":"workspace_tasks","columns":["sequence","task_id","project_id","execution_id"],"touched":[[{"integer":7}]],"rows":[[{"integer":7},{"text":"t"},{"text":"p"},{"text":"execution"}]]}],"sequences":null}"#;
        let purge = br#"{"snapshot":false,"tables":[{"name":"workspace_requests","columns":["rowid","project_id","actor_id","request_id","operation","receipt_json"],"touched":[],"rows":[[{"integer":3},{"text":"p"},{"text":"a"},{"text":"r"},{"text":"tasks.create"},{"text":"{\"target\":\"t\",\"recordedAt\":\"created\",\"outcome\":\"recorded\"}"}]]},{"name":"workspace_tasks","columns":["sequence","task_id","project_id","execution_id"],"touched":[[{"integer":7}]],"rows":[]}],"sequences":null}"#;
        let pending = Some(("p", "a", "r", "created"));
        let find = |task, pending| materialized_draft(&root.0, &generation, "/test", task, pending);
        let mut cursor = log::create(&root.0, &generation, snapshot)?;
        assert_eq!(find("t", None)?, Some(true));
        assert_eq!(find("other", pending)?, Some(true));

        log::append(&root.0, &generation, &mut cursor, start)?;
        assert_eq!(find("t", pending)?, Some(false));

        let before_purge = cursor.clone();
        log::append(&root.0, &generation, &mut cursor, purge)?;
        assert_eq!(find("t", pending)?, None);
        assert!(matches!(
            find("t", Some(("p", "a", "r", "mismatched"))),
            Err(CoreError::Refused("invalid_owner_command"))
        ));
        assert_eq!(find("other", Some(("p", "wrong", "r", "created")))?, None);

        let pending_at = |tip: &log::Cursor, created: &str| {
            let mut draft =
                crate::store::owner_commands::DraftDisplay::for_test("t".into(), "Draft".into());
            draft.request_id = "r".into();
            draft.created_at = created.into();
            unsettled_drafts(&root.0, &generation, "/test", tip, "p", "a", vec![draft])
        };
        assert!(pending_at(&cursor, "created")?.is_empty());
        assert!(matches!(
            pending_at(&cursor, "mismatched"),
            Err(CoreError::Refused("invalid_owner_command"))
        ));
        assert_eq!(pending_at(&before_purge, "created")?.len(), 1);
        Ok(())
    }
}
