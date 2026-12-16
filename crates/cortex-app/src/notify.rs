//! Change notifications: `App::subscribe` callbacks run on any state or transcript change.
//!
//! Transcript updates arrive in bursts (one per streamed chunk), so notifications are coalesced:
//! the first one fires immediately (leading edge); further ones inside the interval collapse into a
//! single trailing notification fired when the interval ends, so the last change is never lost.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Default coalescing window.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(150);

type Callback = Box<dyn Fn() + Send + Sync>;

struct State {
    interval: Duration,
    last: Option<Instant>,
    /// A notification arrived inside the window and a trailing fire is scheduled.
    trailing: bool,
}

struct Inner {
    subscribers: Mutex<Vec<Callback>>,
    state: Mutex<State>,
}

impl Inner {
    fn fire(&self) {
        for f in self.subscribers.lock().unwrap().iter() {
            f();
        }
    }
}

pub struct Notifier {
    inner: Arc<Inner>,
}

impl Default for Notifier {
    fn default() -> Self {
        Self::with_interval(DEFAULT_INTERVAL)
    }
}

impl Notifier {
    pub fn new() -> Self {
        Self::default()
    }
    /// `Duration::ZERO` disables coalescing.
    pub fn with_interval(interval: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                subscribers: Mutex::new(vec![]),
                state: Mutex::new(State { interval, last: None, trailing: false }),
            }),
        }
    }
    pub fn set_interval(&self, interval: Duration) {
        self.inner.state.lock().unwrap().interval = interval;
    }
    pub fn subscribe(&self, f: impl Fn() + Send + Sync + 'static) {
        self.inner.subscribers.lock().unwrap().push(Box::new(f));
    }

    pub fn notify(&self) {
        let wait = {
            let mut st = self.inner.state.lock().unwrap();
            let now = Instant::now();
            let due = st.last.map_or(Duration::ZERO, |l| (l + st.interval).saturating_duration_since(now));
            if due.is_zero() {
                st.last = Some(now);
                None
            } else if st.trailing {
                return; // the scheduled trailing fire covers this change
            } else {
                st.trailing = true;
                Some(due)
            }
        };
        match wait {
            None => self.inner.fire(),
            Some(due) => {
                let inner = self.inner.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(due);
                    {
                        let mut st = inner.state.lock().unwrap();
                        st.trailing = false;
                        st.last = Some(Instant::now());
                    }
                    inner.fire();
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counting(n: &Notifier) -> Arc<AtomicUsize> {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        n.subscribe(move || {
            h.fetch_add(1, Ordering::SeqCst);
        });
        hits
    }

    #[test]
    fn notifies_every_subscriber() {
        let n = Notifier::with_interval(Duration::ZERO);
        let a = counting(&n);
        let b = counting(&n);
        n.notify();
        n.notify();
        assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (2, 2));
    }

    #[test]
    fn a_burst_is_coalesced_into_leading_and_trailing_notifications() {
        let n = Notifier::with_interval(Duration::from_millis(80));
        let hits = counting(&n);
        for _ in 0..200 {
            n.notify();
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "leading edge fires at once, the rest wait");
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(hits.load(Ordering::SeqCst), 2, "exactly one trailing notification covers the burst");
    }

    #[test]
    fn a_single_notification_has_no_trailing_echo() {
        let n = Notifier::with_interval(Duration::from_millis(40));
        let hits = counting(&n);
        n.notify();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        n.notify();
        assert_eq!(hits.load(Ordering::SeqCst), 2, "a quiet period re-arms the leading edge");
    }

    #[test]
    fn the_last_change_of_a_burst_is_always_delivered() {
        let n = Notifier::with_interval(Duration::from_millis(60));
        let seen = Arc::new(AtomicUsize::new(0));
        let value = Arc::new(AtomicUsize::new(0));
        let (s, v) = (seen.clone(), value.clone());
        n.subscribe(move || s.store(v.load(Ordering::SeqCst), Ordering::SeqCst));
        for i in 1..=50 {
            value.store(i, Ordering::SeqCst);
            n.notify();
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(seen.load(Ordering::SeqCst), 50, "the subscriber observed the final state");
    }
}
