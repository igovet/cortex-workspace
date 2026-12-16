//! Change notifications: `App::subscribe` callbacks run on any state or transcript change.
use std::sync::Mutex;

type Callback = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Notifier {
    subscribers: Mutex<Vec<Callback>>,
}

impl Notifier {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn subscribe(&self, f: impl Fn() + Send + Sync + 'static) {
        self.subscribers.lock().unwrap().push(Box::new(f));
    }
    pub fn notify(&self) {
        for f in self.subscribers.lock().unwrap().iter() {
            f();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn notifies_every_subscriber() {
        let n = Notifier::new();
        let hits = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let h = hits.clone();
            n.subscribe(move || {
                h.fetch_add(1, Ordering::SeqCst);
            });
        }
        n.notify();
        n.notify();
        assert_eq!(hits.load(Ordering::SeqCst), 4);
    }
}
