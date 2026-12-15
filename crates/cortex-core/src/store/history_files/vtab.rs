//! Read-only SQLite cursors over immutable history file roots. The caller
//! supplies the root from its own SQL snapshot, including uncommitted changes.
use super::index::{Cursor, Index, Scan};
use crate::{CoreError, CoreResult};
use rusqlite::{
    ffi,
    types::{Type, Value},
    vtab::{
        Context, Filters, IndexConstraintOp::*, IndexInfo, Module, VTab, VTabConnection, VTabCursor,
    },
    Connection, Error, Result,
};
use std::{
    borrow::Cow,
    ffi::{c_int, CStr},
    ops::Bound::{Excluded, Included, Unbounded},
    sync::Arc,
};

pub(super) fn register(db: &Connection, index: Arc<Index>) -> CoreResult<()> {
    const MODULE: Module<History> = Module::eponymous_only_module();
    db.create_module(c"cortex_host_transcript", &MODULE, Some(index.clone()))?;
    db.create_module(c"cortex_host_updates", &MODULE, Some(index))?;
    Ok(())
}

#[repr(C)]
struct History {
    base: ffi::sqlite3_vtab,
    index: Arc<Index>,
    transcript: bool,
}

#[repr(C)]
struct Reader {
    base: ffi::sqlite3_vtab_cursor,
    index: Arc<Index>,
    transcript: bool,
    root: u64,
    cursor: Option<Cursor>,
    row: Option<(i64, Vec<Value>)>,
}

fn invalid() -> Error {
    Error::ModuleError("invalid_history_cursor".into())
}

fn file_error(error: CoreError) -> Error {
    Error::ModuleError(error.code().into())
}

// SAFETY: History is repr(C) with sqlite3_vtab as its first field.
unsafe impl<'vtab> VTab<'vtab> for History {
    type Aux = Arc<Index>;
    type Cursor = Reader;

    fn connect(
        _: &mut VTabConnection,
        aux: Option<&Self::Aux>,
        module: &[u8],
        _: &[u8],
        _: &[u8],
        _: &[&[u8]],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        let transcript = module == b"cortex_host_transcript";
        let schema = if transcript {
            c"CREATE TABLE x(id INTEGER,session_id TEXT,seq INTEGER,kind TEXT,text TEXT,attachments_json TEXT,message_id TEXT,created_at TEXT,root INTEGER HIDDEN)"
        } else {
            c"CREATE TABLE x(session_id TEXT,seq INTEGER,update_json TEXT,created_at TEXT,root INTEGER HIDDEN,tool_call_id TEXT HIDDEN)"
        };
        Ok((
            Cow::Borrowed(schema),
            Self {
                base: ffi::sqlite3_vtab::default(),
                index: aux.ok_or_else(invalid)?.clone(),
                transcript,
            },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let (session, seq, ident, root) = if self.transcript {
            (1, 2, 6, 8)
        } else {
            (0, 1, 5, 4)
        };
        // SQLite rechecks all predicates. A single bound per side is enough
        // to seek. Equality takes priority over a pair of range bounds.
        let mut args = [None; 9];
        for (i, term) in info.constraints().enumerate() {
            if !term.is_usable() {
                continue;
            }
            let col = term.column();
            let op = term.operator();
            let slot = if col == root && op == SQLITE_INDEX_CONSTRAINT_EQ {
                0
            } else if (col == -1 || self.transcript && col == 0) && op == SQLITE_INDEX_CONSTRAINT_EQ
            {
                1
            } else if col == session && op == SQLITE_INDEX_CONSTRAINT_EQ {
                2
            } else if col == seq || col == ident {
                let base = if col == seq { 3 } else { 6 };
                base + match op {
                    SQLITE_INDEX_CONSTRAINT_EQ => 0,
                    SQLITE_INDEX_CONSTRAINT_GT | SQLITE_INDEX_CONSTRAINT_GE => 1,
                    SQLITE_INDEX_CONSTRAINT_LT | SQLITE_INDEX_CONSTRAINT_LE => 2,
                    _ => continue,
                }
            } else {
                continue;
            };
            if (col == session || col == ident) && info.collation(i)? != "BINARY" {
                continue;
            }
            let strict = matches!(op, SQLITE_INDEX_CONSTRAINT_GT | SQLITE_INDEX_CONSTRAINT_LT);
            args[slot] = Some((i, strict));
        }
        if args[0].is_none() {
            return Ok(false);
        }
        let point = args[1].is_some();
        if point {
            args[2..].fill(None);
        } else if args[2].is_none() {
            // Ordered rowid walk for snapshot export. Secondary keys only
            // have meaning inside a session.
            args[3..].fill(None);
        }
        if args[3].is_some() {
            args[4..6].fill(None);
        }
        if args[6].is_some() {
            args[7..].fill(None);
        }
        let session_key = args[2].is_some();
        let identity_range = args[7].is_some() || args[8].is_some();
        let rows = if point || args[3].is_some() {
            1
        } else if args[6].is_some() {
            8
        } else if identity_range || args[4].is_some() || args[5].is_some() {
            64
        } else if session_key {
            1024
        } else {
            1_000_000_000
        };
        info.set_estimated_rows(rows);
        info.set_estimated_cost(rows as f64);
        // An identity range is sorted by (identity, seq), so SQLite must
        // still merge its rows when the caller requests a global seq order.
        if info.num_of_order_by() == 1 {
            let order = info.order_bys().next().ok_or_else(invalid)?;
            let col = order.column();
            let desc = order.is_order_by_desc();
            if point
                || (session_key && !identity_range && col == seq)
                || (!session_key && (col == -1 || self.transcript && col == 0))
            {
                info.set_order_by_consumed(true);
                info.set_idx_num(i32::from(desc));
            }
        }
        let mut plan = Vec::new();
        for (slot, arg) in args.into_iter().enumerate() {
            let Some((i, strict)) = arg else { continue };
            let name = match (slot, strict) {
                (0, _) => "root",
                (1, _) => "rowid",
                (2, _) => "session",
                (3, _) => "seq=",
                (4, true) => "seq>",
                (4, false) => "seq>=",
                (5, true) => "seq<",
                (5, false) => "seq<=",
                (6, _) => "identity=",
                (7, true) => "identity>",
                (7, false) => "identity>=",
                (8, true) => "identity<",
                (8, false) => "identity<=",
                _ => return Err(invalid()),
            };
            plan.push(name);
            info.constraint_usage(i).set_argv_index(plan.len() as c_int);
        }
        info.set_idx_str(&plan.join(","));
        Ok(true)
    }

    fn open(&mut self) -> Result<Reader> {
        Ok(Reader {
            base: ffi::sqlite3_vtab_cursor::default(),
            index: self.index.clone(),
            transcript: self.transcript,
            root: 0,
            cursor: None,
            row: None,
        })
    }
}

// SAFETY: Reader is repr(C) with sqlite3_vtab_cursor first. Its file cursor
// and index handle are owned, with no borrowed SQLite values across callbacks.
unsafe impl VTabCursor for Reader {
    fn filter(&mut self, desc: c_int, plan: Option<&str>, args: &Filters<'_>) -> Result<()> {
        self.cursor = None;
        self.row = None;
        let mut scan = Scan {
            descending: desc != 0,
            ..Scan::default()
        };
        let mut identity = (Unbounded, Unbounded);
        for (i, key) in plan.ok_or_else(invalid)?.split(',').enumerate() {
            if i >= args.len() {
                return Err(invalid());
            }
            if key != "root" && args[i].data_type() == Type::Null {
                return Ok(());
            }
            match key {
                "root" => self.root = u64::try_from(args.get::<i64>(i)?).map_err(|_| invalid())?,
                "rowid" => scan.rowid = Some(args.get(i)?),
                "session" => scan.session = Some(args.get(i)?),
                "seq=" => {
                    let seq = args.get(i)?;
                    scan.seq = (Included(seq), Included(seq));
                }
                "seq>" => scan.seq.0 = Excluded(args.get(i)?),
                "seq>=" => scan.seq.0 = Included(args.get(i)?),
                "seq<" => scan.seq.1 = Excluded(args.get(i)?),
                "seq<=" => scan.seq.1 = Included(args.get(i)?),
                "identity=" => {
                    let value: String = args.get(i)?;
                    identity = (Included(value.clone()), Included(value));
                }
                "identity>" => identity.0 = Excluded(args.get(i)?),
                "identity>=" => identity.0 = Included(args.get(i)?),
                "identity<" => identity.1 = Excluded(args.get(i)?),
                "identity<=" => identity.1 = Included(args.get(i)?),
                _ => return Err(invalid()),
            }
        }
        if identity != (Unbounded, Unbounded) {
            scan.ident = Some(identity);
        }
        self.cursor = Some(self.index.cursor(self.root, scan).map_err(file_error)?);
        self.next()
    }

    fn next(&mut self) -> Result<()> {
        self.row = self
            .cursor
            .as_mut()
            .ok_or_else(invalid)?
            .next()
            .map_err(file_error)?;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.row.is_none()
    }

    fn column(&self, ctx: &mut Context, col: c_int) -> Result<()> {
        let (_, values) = self.row.as_ref().ok_or_else(invalid)?;
        match (self.transcript, col) {
            (true, 8) | (false, 4) => {
                ctx.set_result(i64::try_from(self.root).map_err(|_| invalid())?)
            }
            (false, 5) => {
                let Some(Value::Text(json)) = values.get(2) else {
                    return Err(invalid());
                };
                ctx.set_result(super::index::tool_call_id(json))
            }
            _ => ctx.set_result(values.get(col as usize).ok_or_else(invalid)?),
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.row.as_ref().ok_or_else(invalid)?.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{history_files, journal, schema};

    fn plan(db: &Connection, sql: &str, expected: &str) -> CoreResult<()> {
        let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let steps = stmt
            .raw_query()
            .mapped(|r| r.get::<_, String>(3))
            .collect::<Result<Vec<_>>>()?;
        assert!(steps.iter().any(|s| s.contains(expected)), "{steps:?}");
        assert!(
            !steps.iter().any(|s| s.contains("TEMP B-TREE")),
            "{steps:?}"
        );
        Ok(())
    }

    #[test]
    fn history_seeks_by_call_message_sequence_and_rowid() -> CoreResult<()> {
        let dir = journal::tests::Scratch::new();
        let db = Connection::open_in_memory()?;
        schema::install(&db)?;
        for first in [false, true] {
            plan(
                &db,
                &journal::call_updates_sql(&db, first)?,
                "host_updates_by_call",
            )?;
        }
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(dir.0.join("history"))?;
        history_files::install(&db, Arc::new(Index::new(file)?), true)?;
        db.execute_batch(
            r#"INSERT INTO acp_host_sessions VALUES ('s','/',NULL,'{}','{}','[]','now',NULL);
               INSERT INTO host_updates VALUES
                    ('s',1,'{"toolCallId":"a:1"}','now'),
                    ('s',2,'malformed','now'),
                    ('s',4,'{"toolCallId":"a:1"}','now'),
                    ('s',6,'{"toolCallId":"a:1"}','now');
               INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES
                    ('s',3,'agent_message','chunk','a:1','now'),
                    ('s',5,'user_message','user',NULL,'now');"#,
        )?;
        for (first, want) in [(true, vec![1]), (false, vec![4, 1])] {
            let sql = journal::call_updates_sql(&db, first)?;
            plan(&db, &sql, "root,session,seq<=,identity=")?;
            let found = db
                .prepare(&sql)?
                .query_map(("s", 5, "a:1"), |r| r.get::<_, i64>(0))?
                .collect::<Result<Vec<_>>>()?;
            assert_eq!(found, want);
        }
        for (query, expected) in [
            (
                "SELECT text FROM host_transcript WHERE session_id='s' AND message_id='a:1'",
                "root,session,identity=",
            ),
            (
                "SELECT text FROM host_transcript WHERE session_id='s' AND message_id>='a:' AND message_id<'a;'",
                "root,session,identity>=,identity<",
            ),
            (
                "SELECT seq FROM host_updates WHERE session_id='s' AND seq>1 AND seq<=4 ORDER BY seq DESC",
                "root,session,seq>,seq<=",
            ),
            ("SELECT text FROM host_transcript WHERE id=1", "root,rowid"),
            (
                "SELECT rowid FROM cortex_host_updates((SELECT root FROM history_roots WHERE name='host_updates')) WHERE rowid=1",
                "root,rowid",
            ),
        ] {
            plan(&db, query, expected)?;
        }
        Ok(())
    }
}
