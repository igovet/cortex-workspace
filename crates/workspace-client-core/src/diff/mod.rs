//! Ordered, keyed row reconciliation without toolkit dependencies.

mod keyed;
mod notify;

pub use keyed::{ChangeSet, DiffError, KeyedRows, RowOp};
pub use notify::{Notifier, RowChangeSink};

#[cfg(test)]
mod tests;
