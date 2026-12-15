//! A view write publishes a new immutable file root in the surrounding
//! transaction. Statement rollback and ROLLBACK TO restore the old root and
//! the captured identities together. Replay sets roots directly, with
//! application triggers disabled.
use super::{Index, Table};
use crate::{CoreError, CoreResult};
use rusqlite::{
    functions::{Context, FunctionFlags},
    types::Value,
    Connection,
};
use std::sync::Arc;

const INVALID: CoreError = CoreError::Refused("invalid_history_row");

fn sql_error(error: CoreError) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(Box::new(std::io::Error::other(error.code())))
}

fn root_arg(ctx: &Context<'_>, column: usize) -> rusqlite::Result<u64> {
    u64::try_from(ctx.get::<i64>(column)?).map_err(|_| sql_error(INVALID))
}

fn mutate(index: &Index, ctx: &Context<'_>) -> CoreResult<u64> {
    if ctx.len() < 5 {
        return Err(INVALID);
    }
    let table = match ctx.get::<String>(0)?.as_str() {
        "host_transcript" => Table::Transcript,
        "host_updates" => Table::Updates,
        _ => return Err(INVALID),
    };
    let mut root = root_arg(ctx, 1)?;
    let op = ctx.get::<String>(2)?;
    let old = ctx.get::<Option<i64>>(3)?;
    if op == "DELETE" {
        let id = old.ok_or(INVALID)?;
        return index.delete(root, id);
    }
    let id = ctx.get::<i64>(4)?;
    match (op.as_str(), old) {
        ("INSERT", None) => (),
        ("UPDATE", Some(previous)) => {
            if index.get(root, previous)?.is_none() {
                return Err(INVALID);
            }
            if previous != id {
                root = index.delete(root, previous)?;
            }
        }
        _ => return Err(INVALID),
    }
    let (start, width) = match table {
        Table::Transcript => (4, 8),
        Table::Updates => (5, 4),
    };
    if ctx.len() != start + width {
        return Err(INVALID);
    }
    let row = (start..ctx.len())
        .map(|column| ctx.get::<Value>(column))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let valid = match row.as_slice() {
        [Value::Integer(_), Value::Text(_), Value::Integer(_), Value::Text(kind), Value::Text(_), Value::Null | Value::Text(_), Value::Null | Value::Text(_), Value::Text(_)] =>
        {
            matches!(kind.as_str(), "user_message" | "agent_message")
        }
        [Value::Text(_), Value::Integer(_), Value::Text(_), Value::Text(_)] => true,
        _ => false,
    };
    if !valid {
        return Err(INVALID);
    }
    if old == Some(id) {
        index.put(root, table, id, &row)
    } else {
        index.insert(root, table, id, &row)
    }
}

pub(super) fn install(db: &Connection, index: Arc<Index>, first: bool) -> CoreResult<()> {
    let flags = FunctionFlags::SQLITE_UTF8;
    let files = index.clone();
    db.create_scalar_function("cortex_history_mutate", -1, flags, move |ctx| {
        i64::try_from(mutate(&files, ctx).map_err(sql_error)?).map_err(|_| sql_error(INVALID))
    })?;
    let files = index.clone();
    db.create_scalar_function("cortex_history_next", 2, flags, move |ctx| {
        let max = files
            .max_id(root_arg(ctx, 0)?)
            .map_err(sql_error)?
            .unwrap_or(0);
        max.max(ctx.get::<i64>(1)?)
            .checked_add(1)
            .ok_or_else(|| sql_error(INVALID))
    })?;
    db.create_scalar_function("cortex_history_lookup", 3, flags, move |ctx| {
        index
            .lookup(root_arg(ctx, 0)?, &ctx.get::<String>(1)?, ctx.get(2)?)
            .map_err(sql_error)?
            .ok_or_else(|| sql_error(INVALID))
    })?;
    if !first {
        return Ok(());
    }
    if db
        .prepare("SELECT 1 FROM host_transcript UNION ALL SELECT 1 FROM host_updates LIMIT 1")?
        .exists([])?
    {
        return Err(INVALID);
    }
    db.execute_batch(
        "DROP TABLE host_transcript;
         DROP TABLE host_updates;
         CREATE TABLE history_roots(
           name TEXT PRIMARY KEY, root INTEGER NOT NULL,
           touched INTEGER, previous INTEGER, ambiguous INTEGER NOT NULL DEFAULT 0
         ) WITHOUT ROWID;
         INSERT INTO history_roots(name,root) VALUES ('host_transcript',0),('host_updates',0);",
    )?;
    for (name, columns, old, insert, update) in [
        (
            "host_transcript",
            "session_id,seq,kind,text,attachments_json,message_id,created_at",
            "OLD.id",
            "coalesce(NEW.id,cortex_history_next(root,coalesce((SELECT seq FROM sqlite_sequence WHERE name='host_transcript'),0)))",
            "NEW.id",
        ),
        (
            "host_updates",
            "session_id,seq,update_json,created_at",
            "cortex_history_lookup(root,OLD.session_id,OLD.seq)",
            "cortex_history_next(root,0)",
            "cortex_history_lookup(root,OLD.session_id,OLD.seq)",
        ),
    ] {
        let id = if name == "host_transcript" { "id," } else { "" };
        let values = columns.split(',').map(|col| format!("NEW.{col}")).collect::<Vec<_>>().join(",");
        let sequence = if name == "host_transcript" {
            "INSERT INTO sqlite_sequence(name,seq) SELECT 'host_transcript',0
               WHERE NOT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name='host_transcript');
             UPDATE sqlite_sequence SET seq=max(seq,(SELECT touched FROM history_roots WHERE name='host_transcript'))
               WHERE name='host_transcript';"
        } else {
            ""
        };
        let fk = "SELECT RAISE(ABORT,'FOREIGN KEY constraint failed') WHERE NOT EXISTS
            (SELECT 1 FROM acp_host_sessions WHERE session_id=NEW.session_id);";
        let check = "SELECT RAISE(ABORT,'missing_history_root') WHERE changes()<>1;";
        db.execute_batch(&format!(
            "CREATE VIEW {name} AS SELECT {id}{columns}
                FROM cortex_{name}((SELECT root FROM history_roots WHERE name='{name}'));
             CREATE TRIGGER {name}_insert INSTEAD OF INSERT ON {name} BEGIN
                {fk}
                UPDATE history_roots SET
                    root=cortex_history_mutate(name,root,'INSERT',NULL,{insert},{values}),
                    touched={insert},previous=NULL,ambiguous=0 WHERE name='{name}';
                {check}
                {sequence}
             END;
             CREATE TRIGGER {name}_update INSTEAD OF UPDATE ON {name} BEGIN
                {fk}
                UPDATE history_roots SET
                    root=cortex_history_mutate(name,root,'UPDATE',{old},{update},{values}),
                    touched={update},previous={old},ambiguous=OLD.session_id IS NOT NEW.session_id
                    WHERE name='{name}';
                {check}
             END;
             CREATE TRIGGER {name}_delete INSTEAD OF DELETE ON {name} BEGIN
                UPDATE history_roots SET
                    root=cortex_history_mutate(name,root,'DELETE',{old},NULL),
                    touched={old},previous=NULL,ambiguous=1 WHERE name='{name}';
                {check}
             END;"
        ))?;
    }
    for (event, guard) in [
        ("DELETE", "1"),
        ("UPDATE", "NEW.session_id IS NOT OLD.session_id"),
    ] {
        db.execute_batch(&format!(
            "CREATE TRIGGER history_session_{event} BEFORE {event} ON acp_host_sessions
             WHEN {guard} BEGIN
                SELECT RAISE(ABORT,'FOREIGN KEY constraint failed')
                WHERE EXISTS(SELECT 1 FROM host_transcript WHERE session_id=OLD.session_id)
                   OR EXISTS(SELECT 1 FROM host_updates WHERE session_id=OLD.session_id);
             END;"
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{history_files, journal::tests::Scratch, outbox, schema};

    #[test]
    fn history_views_enforce_session_keys_and_transactional_notifications() -> CoreResult<()> {
        let scratch = Scratch::new();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(scratch.0.join("history"))?;
        let mut db = Connection::open_in_memory()?;
        db.execute_batch("PRAGMA foreign_keys=ON")?;
        let tx = db.transaction()?;
        schema::install(&tx)?;
        history_files::install(&tx, Arc::new(Index::new(file)?), true)?;
        tx.commit()?;
        db.execute_batch(
            "INSERT INTO workspace_projects VALUES ('p','/fixture','owner','now',1);
             INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                VALUES ('task','p','description','execution','now');
             INSERT INTO workspace_executions VALUES ('execution','task','runtime','s',1,1,'now');
             INSERT INTO acp_host_sessions VALUES ('s','/fixture',NULL,'{}','{}','[]','now',NULL);",
        )?;
        outbox::install(&mut db)?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                VALUES ('s',1,'user_message','hello','a'),('s',3,'agent_message','reply','b');
             INSERT INTO host_updates VALUES ('s',2,'{}','c');",
        )?;
        let count = |kind: &str| {
            tx.query_row(
                "SELECT count(*) FROM workspace_outbox WHERE kind=?",
                [kind],
                |r| r.get::<_, i64>(0),
            )
        };
        assert_eq!(count("execution_history")?, 1);
        for invalid in [
            "INSERT INTO host_updates VALUES ('unknown',1,'{}','d')",
            "INSERT INTO host_updates VALUES ('s',2,'{}','d')",
            "UPDATE host_transcript SET seq=3 WHERE id=1",
            "UPDATE host_updates SET session_id='other'",
            "UPDATE host_transcript SET kind='unknown'",
        ] {
            assert!(tx.execute_batch(invalid).is_err(), "{invalid}");
        }
        assert_eq!(count("execution_history_reset")?, 0);
        assert_eq!(
            tx.query_row("SELECT count(*) FROM temp.workspace_outbox_seen WHERE scope='history_reset' AND epoch=cortex_workspace_epoch()", [], |r| r.get::<_, i64>(0))?,
            0,
            "a rejected edit must release its notification mark"
        );
        for delete in ["DELETE FROM host_transcript", "DELETE FROM host_updates"] {
            tx.execute_batch("SAVEPOINT partial")?;
            tx.execute_batch(delete)?;
            assert_eq!(count("execution_history_reset")?, 1, "{delete}");
            assert!(tx.execute_batch("DELETE FROM acp_host_sessions").is_err());
            assert!(tx
                .execute_batch("UPDATE acp_host_sessions SET session_id='other'")
                .is_err());
            tx.execute_batch("ROLLBACK TO partial; RELEASE partial")?;
            assert_eq!(count("execution_history_reset")?, 0);
        }
        tx.execute_batch(
            "DELETE FROM host_transcript; DELETE FROM host_updates; DELETE FROM acp_host_sessions;",
        )?;
        tx.commit()?;
        Ok(())
    }
}
