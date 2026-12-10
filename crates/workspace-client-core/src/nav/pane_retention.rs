//! Retention decisions for inactive pane state, independent of screen rendering.
use std::collections::HashMap;

pub const MAX_RETAINED_PANES: usize = 3;
pub const PANE_IDLE_TTL_MS: u64 = 5 * 60_000;
pub const PANE_RETENTION_TICK_MS: u64 = 60_000;

pub fn pane_is_idle(now: u64, last_active: Option<u64>, ttl: u64) -> bool {
    last_active.is_some_and(|last| now >= last && now - last >= ttl)
}

/// A caller must set `may_release` false for unsent or in-flight work.
pub fn should_release_pane(
    id: u64,
    active_id: u64,
    now: u64,
    last_active: &HashMap<u64, u64>,
    recent: &[u64],
    may_release: bool,
    ttl: u64,
) -> bool {
    id != active_id
        && may_release
        && (!recent.contains(&id) || pane_is_idle(now, last_active.get(&id).copied(), ttl))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protects_active_and_busy_panes_and_releases_idle_or_old() {
        let last = HashMap::from([(1, 0), (2, 0)]);
        assert!(!should_release_pane(
            1,
            1,
            300_000,
            &last,
            &[],
            true,
            PANE_IDLE_TTL_MS
        ));
        assert!(!should_release_pane(
            2,
            1,
            300_000,
            &last,
            &[],
            false,
            PANE_IDLE_TTL_MS
        ));
        assert!(should_release_pane(
            2,
            1,
            300_000,
            &last,
            &[2],
            true,
            PANE_IDLE_TTL_MS
        ));
        assert!(!should_release_pane(
            2,
            1,
            299_999,
            &last,
            &[2],
            true,
            PANE_IDLE_TTL_MS
        ));
        assert!(should_release_pane(
            3,
            1,
            0,
            &last,
            &[],
            true,
            PANE_IDLE_TTL_MS
        ));
        assert!(!pane_is_idle(1, Some(2), PANE_IDLE_TTL_MS));
    }
}
