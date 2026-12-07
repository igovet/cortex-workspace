use super::ChangeSet;

/// Toolkit adapters receive a batch only when there are actual row changes.
pub trait RowChangeSink<K, T> {
    fn rows_changed(&mut self, changes: &ChangeSet<K, T>);
}

impl<K, T, F: FnMut(&ChangeSet<K, T>)> RowChangeSink<K, T> for F {
    fn rows_changed(&mut self, changes: &ChangeSet<K, T>) {
        self(changes);
    }
}

pub struct Notifier<K, T> {
    sink: Box<dyn RowChangeSink<K, T>>,
}

impl<K, T> Notifier<K, T> {
    pub fn new(sink: impl RowChangeSink<K, T> + 'static) -> Self {
        Self {
            sink: Box::new(sink),
        }
    }

    pub fn notify(&mut self, changes: &ChangeSet<K, T>) {
        if !changes.is_empty() {
            self.sink.rows_changed(changes);
        }
    }
}
