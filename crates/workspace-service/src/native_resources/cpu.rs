use std::{
    fs,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) const BUSY_PERCENT: f64 = 80.0;
const MIN_WINDOW: Duration = Duration::from_millis(100);
const MAX_WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct Counters {
    busy: u64,
    idle: u64,
}

impl Counters {
    fn parse(stat: &str) -> Option<Self> {
        // Linux reports the aggregate on the unlabeled-by-index "cpu" line.
        // guest and guest_nice are already included in user and nice.
        let mut fields = stat.lines().next()?.split_whitespace();
        if fields.next()? != "cpu" {
            return None;
        }
        let mut ticks = [0u64; 8];
        for (index, tick) in ticks.iter_mut().enumerate() {
            if let Some(field) = fields.next() {
                *tick = field.parse().ok()?;
            } else if index < 4 {
                return None;
            }
        }
        // iowait is idle CPU time, distinct from runnable work.
        let idle = ticks[3].checked_add(ticks[4])?;
        let busy = [0, 1, 2, 5, 6, 7]
            .into_iter()
            .try_fold(0u64, |total, index| total.checked_add(ticks[index]))?;
        Some(Self { busy, idle })
    }

    fn utilization_since(self, previous: Self) -> Option<f64> {
        let busy = self.busy.checked_sub(previous.busy)?;
        let idle = self.idle.checked_sub(previous.idle)?;
        let total = busy.checked_add(idle)?;
        (total != 0).then(|| 100.0 * busy as f64 / total as f64)
    }
}

#[derive(Default)]
struct Sampler {
    previous: Option<(Instant, Counters)>,
    utilization: Option<f64>,
}

impl Sampler {
    fn sample(&mut self, now: Instant, read: impl FnOnce() -> Option<Counters>) -> Option<f64> {
        let elapsed = self
            .previous
            .map(|(at, _)| now.saturating_duration_since(at));
        if elapsed.is_some_and(|elapsed| elapsed < MIN_WINDOW) {
            return self.utilization;
        }
        let current = read();
        self.utilization = elapsed
            .filter(|&elapsed| elapsed <= MAX_WINDOW)
            .and_then(|_| current?.utilization_since(self.previous?.1));
        self.previous = current.map(|counters| (now, counters));
        self.utilization
    }
}

pub(super) fn utilization() -> Option<f64> {
    static SAMPLER: Mutex<Sampler> = Mutex::new(Sampler {
        previous: None,
        utilization: None,
    });
    let mut sampler = SAMPLER.lock().unwrap_or_else(|error| error.into_inner());
    sampler.sample(Instant::now(), || {
        Counters::parse(&fs::read_to_string("/proc/stat").ok()?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_busy_time_excludes_idle_iowait_and_double_counted_guests() {
        let first = Counters::parse("cpu 100 0 0 200 0 0 0 0 0 0\n").unwrap();
        let later = Counters::parse("cpu 110 0 0 260 10 0 0 0 9 0\ncpu0 110 0 0 0\n").unwrap();
        assert_eq!(later.utilization_since(first), Some(12.5));
        assert!(Counters::parse("cpu0 0 0 0 0\n").is_none());
        assert!(Counters::parse("cpu 2 bad 0 4\n").is_none());
    }

    #[test]
    fn unknown_or_reset_samples_recover_without_a_blocking_read() {
        let start = Instant::now();
        let mut sampler = Sampler::default();
        let counters = |busy, idle| Some(Counters { busy, idle });
        assert_eq!(sampler.sample(start, || counters(100, 100)), None);
        assert_eq!(
            sampler.sample(start, || panic!("cannot yet take another sample")),
            None
        );
        let at = |step| start + MIN_WINDOW * step;
        assert_eq!(sampler.sample(at(1), || counters(180, 120)), Some(80.0));
        assert_eq!(sampler.sample(at(2), || counters(185, 215)), Some(5.0));
        assert_eq!(sampler.sample(at(3), || counters(185, 215)), None);
        assert_eq!(sampler.sample(at(4), || counters(1, 1)), None);
        assert_eq!(sampler.sample(at(5), || None), None);
        assert_eq!(sampler.sample(at(6), || counters(2, 2)), None);
        assert_eq!(sampler.sample(at(7), || counters(4, 8)), Some(25.0));
        assert_eq!(
            sampler.sample(at(7) + MAX_WINDOW + MIN_WINDOW, || counters(6, 10)),
            None
        );
    }
}
