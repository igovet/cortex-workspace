//! `cortex-xtask webdev-sql`: apply a synthetic web-dev fixture batch to a stopped Dev store.
//!
//! Format 14 serves `host_transcript` and `host_updates` through views over a history index
//! that plain SQLite cannot open, so the fixture writes go through the Core store like the
//! service's own commits do.

use crate::json::Res;
use cortex_core::store::{OpenMode, Store, StoreChannel, StoreRoot};
use std::path::Path;

/// `webdev-sql <state-root> <project-root> <sql-file> [<count-query>]`
/// Runs the batch (no BEGIN/COMMIT; it is one Core transaction) and prints the first
/// column of the optional single-value query.
pub fn run(args: &[String]) -> Res<()> {
    let [state, project, file, rest @ ..] = args else {
        return Err("usage: webdev-sql <state-root> <project-root> <sql-file> [count-query]".into());
    };
    let sql = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
    let key = StoreRoot::new(Path::new(state), StoreChannel::Dev)
        .and_then(|root| root.project_key(Path::new(project)))
        .map_err(|e| e.to_string())?;
    let store = Store::open(key, OpenMode::RuntimeValidate).map_err(|e| e.to_string())?;
    store
        .write(|tx| {
            tx.execute_batch(&sql)?;
            Ok(())
        })
        .map_err(|e| format!("fixture write failed: {e}"))?;
    if let Some(query) = rest.first() {
        let value: String = store
            .read(|db| Ok(db.query_row(query, [], |row| row.get::<_, rusqlite::types::Value>(0).map(|v| match v {
                rusqlite::types::Value::Integer(n) => n.to_string(),
                rusqlite::types::Value::Text(t) => t,
                other => format!("{other:?}"),
            }))?))
            .map_err(|e| e.to_string())?;
        println!("{value}");
    }
    Ok(())
}
