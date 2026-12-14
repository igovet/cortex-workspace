//! Opt-in, bounded storage timing counters.
//!
//! The counters are deliberately process-global and contain no SQL text, keys, task
//! ids, paths, or other request data.  They are disabled unless
//! `CORTEX_SQL_TELEMETRY` is set to a non-empty value other than `0`.
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

const SLOW_US: u64 = 25_000;

#[derive(Default)]
struct Counters {
    read_wait_us: AtomicU64,
    write_wait_us: AtomicU64,
    read_wait_count: AtomicU64,
    write_wait_count: AtomicU64,
    read_sql_us: AtomicU64,
    write_sql_us: AtomicU64,
    read_sql_count: AtomicU64,
    write_sql_count: AtomicU64,
    read_commit_us: AtomicU64,
    write_commit_us: AtomicU64,
    read_commit_count: AtomicU64,
    write_commit_count: AtomicU64,
    slow_read_sql: AtomicU64,
    slow_write_sql: AtomicU64,
    slow_read_commit: AtomicU64,
    slow_write_commit: AtomicU64,
}

static ENABLED: OnceLock<bool> = OnceLock::new();
static COUNTERS: Counters = Counters {
    read_wait_us: AtomicU64::new(0),
    write_wait_us: AtomicU64::new(0),
    read_wait_count: AtomicU64::new(0),
    write_wait_count: AtomicU64::new(0),
    read_sql_us: AtomicU64::new(0),
    write_sql_us: AtomicU64::new(0),
    read_sql_count: AtomicU64::new(0),
    write_sql_count: AtomicU64::new(0),
    read_commit_us: AtomicU64::new(0),
    write_commit_us: AtomicU64::new(0),
    read_commit_count: AtomicU64::new(0),
    write_commit_count: AtomicU64::new(0),
    slow_read_sql: AtomicU64::new(0),
    slow_write_sql: AtomicU64::new(0),
    slow_read_commit: AtomicU64::new(0),
    slow_write_commit: AtomicU64::new(0),
};

/// A point-in-time aggregate. Durations are microseconds; no individual query data
/// is retained. The bounded slow counters use a fixed 25 ms threshold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub read_queue_wait_us: u64,
    pub write_queue_wait_us: u64,
    pub read_queue_wait_count: u64,
    pub write_queue_wait_count: u64,
    pub read_sqlite_us: u64,
    pub write_sqlite_us: u64,
    pub read_sqlite_count: u64,
    pub write_sqlite_count: u64,
    pub read_commit_us: u64,
    pub write_commit_us: u64,
    pub read_commit_count: u64,
    pub write_commit_count: u64,
    pub slow_read_sqlite: u64,
    pub slow_write_sqlite: u64,
    pub slow_read_commit: u64,
    pub slow_write_commit: u64,
}

/// Whether telemetry was enabled when this process first touched the store.
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("CORTEX_SQL_TELEMETRY").is_some_and(|v| v != "0"))
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u64::MAX as u128) as u64
}

fn add(value: &AtomicU64, count: &AtomicU64, slow: &AtomicU64, duration: Duration) {
    let us = micros(duration);
    value.fetch_add(us, Ordering::Relaxed);
    count.fetch_add(1, Ordering::Relaxed);
    if us >= SLOW_US {
        slow.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn queue_wait(read: bool, duration: Duration) {
    if !enabled() {
        return;
    }
    let (value, count) = if read {
        (&COUNTERS.read_wait_us, &COUNTERS.read_wait_count)
    } else {
        (&COUNTERS.write_wait_us, &COUNTERS.write_wait_count)
    };
    value.fetch_add(micros(duration), Ordering::Relaxed);
    count.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn sqlite(read: bool, duration: Duration) {
    if !enabled() {
        return;
    }
    if read {
        add(
            &COUNTERS.read_sql_us,
            &COUNTERS.read_sql_count,
            &COUNTERS.slow_read_sql,
            duration,
        );
    } else {
        add(
            &COUNTERS.write_sql_us,
            &COUNTERS.write_sql_count,
            &COUNTERS.slow_write_sql,
            duration,
        );
    }
}

pub(crate) fn commit(read: bool, duration: Duration) {
    if !enabled() {
        return;
    }
    if read {
        add(
            &COUNTERS.read_commit_us,
            &COUNTERS.read_commit_count,
            &COUNTERS.slow_read_commit,
            duration,
        );
    } else {
        add(
            &COUNTERS.write_commit_us,
            &COUNTERS.write_commit_count,
            &COUNTERS.slow_write_commit,
            duration,
        );
    }
}

/// Read all aggregates. Calling this does not enable telemetry by itself.
pub fn snapshot() -> Snapshot {
    Snapshot {
        read_queue_wait_us: COUNTERS.read_wait_us.load(Ordering::Relaxed),
        write_queue_wait_us: COUNTERS.write_wait_us.load(Ordering::Relaxed),
        read_queue_wait_count: COUNTERS.read_wait_count.load(Ordering::Relaxed),
        write_queue_wait_count: COUNTERS.write_wait_count.load(Ordering::Relaxed),
        read_sqlite_us: COUNTERS.read_sql_us.load(Ordering::Relaxed),
        write_sqlite_us: COUNTERS.write_sql_us.load(Ordering::Relaxed),
        read_sqlite_count: COUNTERS.read_sql_count.load(Ordering::Relaxed),
        write_sqlite_count: COUNTERS.write_sql_count.load(Ordering::Relaxed),
        read_commit_us: COUNTERS.read_commit_us.load(Ordering::Relaxed),
        write_commit_us: COUNTERS.write_commit_us.load(Ordering::Relaxed),
        read_commit_count: COUNTERS.read_commit_count.load(Ordering::Relaxed),
        write_commit_count: COUNTERS.write_commit_count.load(Ordering::Relaxed),
        slow_read_sqlite: COUNTERS.slow_read_sql.load(Ordering::Relaxed),
        slow_write_sqlite: COUNTERS.slow_write_sql.load(Ordering::Relaxed),
        slow_read_commit: COUNTERS.slow_read_commit.load(Ordering::Relaxed),
        slow_write_commit: COUNTERS.slow_write_commit.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_is_bounded_and_has_no_operation_details() {
        sqlite(false, Duration::from_millis(30));
        let value = snapshot();
        if enabled() {
            assert!(value.slow_write_sqlite >= 1);
        }
        assert_eq!(
            std::mem::size_of::<Snapshot>(),
            16 * std::mem::size_of::<u64>()
        );
    }
}
