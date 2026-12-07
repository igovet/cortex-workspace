//! This project's own routing history as the policy reads it.
//!
//! The authority is the project store (`cortex_core::store::routing_history`:
//! outcome rows derived from finished tasks, and decayed per-cell aggregates).
//! Here the aggregates become a read-only [`HistoryTable`] of first-pass success
//! per `(scope, task type, engine, model, effort)`. The table is a cache of the
//! store, read through a live read-only open at most once per [`REFRESH`], and
//! empty whenever the store cannot be read: no history is the cold start, never
//! an error and never a guess.
//!
//! History only informs selection (`auto_policy`): it needs [`auto::HISTORY_MIN`]
//! effective observations before it changes anything, and it never overrides owner
//! policy, an explicit request, a pin or the flagship guard.
use super::auto_policy::HistoryStat;
use cortex_core::{
    store::routing_history::{self, Cell},
    OpenMode, ProjectKey, Store,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// A project's table is re-read from its store at most this often.
pub const REFRESH: Duration = Duration::from_secs(60);
/// Tables kept at once (one per project in use).
const MAX_CACHED: usize = 32;

type Key = (String, String, String, String, String);

/// Decayed observations of first-pass success, by cell.
#[derive(Clone, Debug, Default)]
pub struct HistoryTable {
    cells: BTreeMap<Key, (f64, f64)>,
}

impl HistoryTable {
    pub fn from_cells(cells: Vec<Cell>) -> Self {
        let mut table = Self::default();
        for c in cells.into_iter().filter(|c| c.weight > 0.0) {
            table.cells.insert(
                (c.scope, c.task_type, c.engine, c.model, c.effort),
                (c.weight, c.ok),
            );
        }
        table
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// First-pass success of one pair for one kind of task, or `None` when this
    /// project has no observation of it.
    pub fn stat(
        &self,
        scope: &str,
        task_type: &str,
        engine: &str,
        model: &str,
        effort: &str,
    ) -> Option<HistoryStat> {
        self.cells
            .get(&(
                scope.to_owned(),
                task_type.to_owned(),
                engine.to_owned(),
                model.to_owned(),
                effort.to_owned(),
            ))
            .map(|(weight, ok)| HistoryStat::from_sums(*weight, *ok))
    }
}

static CACHE: Mutex<BTreeMap<String, (Instant, Arc<HistoryTable>)>> = Mutex::new(BTreeMap::new());

fn read(key: &ProjectKey) -> HistoryTable {
    Store::open(key.clone(), OpenMode::LiveReadOnly)
        .and_then(|store| store.read(|db| routing_history::cells(db, routing_history::now_epoch())))
        .map(HistoryTable::from_cells)
        .unwrap_or_default()
}

/// The history table of a project, cached for [`REFRESH`].
pub fn table(key: &ProjectKey) -> Arc<HistoryTable> {
    let name = format!("{}", key.directory().display());
    if let Ok(cache) = CACHE.lock() {
        if let Some((at, table)) = cache.get(&name) {
            if at.elapsed() < REFRESH {
                return table.clone();
            }
        }
    }
    let fresh = Arc::new(read(key));
    if let Ok(mut cache) = CACHE.lock() {
        if cache.len() >= MAX_CACHED {
            cache.clear();
        }
        cache.insert(name, (Instant::now(), fresh.clone()));
    }
    fresh
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(model: &str, effort: &str, weight: f64, ok: f64) -> Cell {
        Cell {
            scope: "worker".into(),
            task_type: "implementation".into(),
            engine: "codex-acp".into(),
            model: model.into(),
            effort: effort.into(),
            weight,
            ok,
            rework: 0.0,
            review_fail: 0.0,
            token_sum: 0.0,
            token_weight: 0.0,
            duration_sum: 0.0,
            duration_weight: 0.0,
        }
    }

    #[test]
    fn an_unobserved_pair_has_no_stat_and_an_empty_table_is_cold_start() {
        assert!(HistoryTable::default().is_empty());
        let t = HistoryTable::from_cells(vec![cell("sol", "high", 10.0, 9.0)]);
        assert!(t
            .stat("worker", "implementation", "codex-acp", "sol", "low")
            .is_none());
        assert!(t
            .stat("review", "implementation", "codex-acp", "sol", "high")
            .is_none());
        assert!(t
            .stat("worker", "debugging", "codex-acp", "sol", "high")
            .is_none());
        // A cell decayed to nothing is not an observation.
        let gone = HistoryTable::from_cells(vec![cell("sol", "high", 0.0, 0.0)]);
        assert!(gone.is_empty());
    }

    #[test]
    fn a_stat_is_the_shrunk_first_pass_rate_of_the_decayed_sums() {
        let t = HistoryTable::from_cells(vec![cell("sol", "high", 20.0, 19.0)]);
        let s = t
            .stat("worker", "implementation", "codex-acp", "sol", "high")
            .unwrap();
        assert!((s.n_eff - 20.0).abs() < 1e-9);
        assert!((s.p_ok - (19.0 + 3.2) / 24.0).abs() < 1e-9);
        assert!(s.promotes() && s.reliable() && !s.demotes());
    }

    #[test]
    fn an_unreadable_store_is_an_empty_table() {
        let root = std::env::temp_dir().join(format!("routing-history-none-{}", uuid_like()));
        std::fs::create_dir_all(&root).unwrap();
        let key = ProjectKey::new(&root, cortex_core::StoreChannel::Dev).unwrap();
        assert!(table(&key).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn finished_work_in_a_real_store_becomes_history_the_policy_can_read() {
        use cortex_core::lifecycle::{self, TaskMachine};
        use serde_json::json;
        let root = std::env::temp_dir().join(format!("routing-history-real-{}", uuid_like()));
        std::fs::create_dir_all(&root).unwrap();
        let key = ProjectKey::new(&root, cortex_core::StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "Work", "owner")
            .unwrap();
        store
            .write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_ROUTE_SELECTED",
                    json!({"assignment_ref":"a1","node":"n1","revision":1,"timing_work_kind":"debugging",
                        "engine":"codex-acp","model":"sol","parameters":{"thought_level":"high"},
                        "decision":{"role_tier":"deep","basis":"auto"}}),
                )?;
                lifecycle::event_tx(
                    db,
                    "t",
                    "WORKER_COMPLETED",
                    json!({"assignment_ref":"a1","attempt_id":"at1","result":{}}),
                )?;
                // The terminal transition records the outcome in the same transaction.
                lifecycle::event_tx(
                    db,
                    "t",
                    "TASK_STATE_CHANGED",
                    json!({"previous":"EXECUTING","state":"FAILED"}),
                )?;
                Ok(())
            })
            .unwrap();
        // A fresh read through the live read-only open sees it; one first-pass success.
        let t = read(&key);
        let s = t
            .stat("worker", "debugging", "codex-acp", "sol", "high")
            .unwrap();
        assert!((s.n_eff - 1.0).abs() < 0.01, "{s:?}");
        assert!(!s.reliable(), "one observation changes nothing yet");
        assert!(t
            .stat("worker", "debugging", "codex-acp", "sol", "low")
            .is_none());
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    fn uuid_like() -> String {
        format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }
}
