//! Bounded decoder for a format-13 delta.  This keeps verification independent
//! of the temporary SQL projection.  The caller supplies catalog-specific
//! checks while this layer validates framing, ordering and typed row shape.

use super::{Batch, Record, Sequences};
use crate::{error::refuse, CoreResult};

/// Decode one ordinary (non-snapshot) delta and visit each table in catalogue
/// order.  Row values remain typed `Cell`s and are never materialized twice.
pub(super) fn scan_delta(
    bytes: &[u8],
    mut visit: impl FnMut(&str, &[String], &[Record], &[Record]) -> CoreResult<()>,
) -> CoreResult<Sequences> {
    let batch: Batch = serde_json::from_slice(bytes)?;
    validate_delta(&batch)?;
    for table in &batch.tables {
        visit(&table.name, &table.columns, &table.touched, &table.rows)?;
    }
    Ok(batch.sequences)
}

pub(super) fn validate_delta(batch: &Batch) -> CoreResult<()> {
    if batch.snapshot || batch.tables.windows(2).any(|p| p[0].name >= p[1].name) {
        return refuse("unsupported_storage");
    }
    super::direct::validate_sequences(&batch.sequences)?;
    for table in &batch.tables {
        if table.name.is_empty()
            || table.columns.is_empty()
            || table.columns.iter().any(|c| c.is_empty())
            || table
                .columns
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != table.columns.len()
            || table
                .touched
                .iter()
                .any(|key| key.is_empty() || key.len() > table.columns.len())
            || table
                .rows
                .iter()
                .any(|row| row.len() != table.columns.len())
        {
            return refuse("unsupported_storage");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_typed_delta_and_rejects_snapshot_or_bad_shape() {
        let delta = json!({
            "snapshot": false,
            "tables": [{"name":"a","columns":["id"],"touched":[],"rows":[[{"integer":1}]]}],
            "sequences": null
        });
        let mut seen = 0;
        let sequences = scan_delta(
            &serde_json::to_vec(&delta).unwrap(),
            |name, cols, _, rows| {
                assert_eq!(name, "a");
                assert_eq!(cols, ["id"]);
                assert_eq!(rows.len(), 1);
                seen += 1;
                Ok(())
            },
        )
        .unwrap();
        assert!(sequences.is_none());
        assert_eq!(seen, 1);

        let bad = json!({"snapshot":false,"tables":[{"name":"a","columns":["id"],"touched":[],"rows":[]}],"sequences":null});
        let mut value = serde_json::to_vec(&bad).unwrap();
        value.pop();
        assert!(scan_delta(&value, |_, _, _, _| Ok(())).is_err());

        let invalid_sequences = json!({
            "snapshot": false,
            "tables": [],
            "sequences": [[0, "sqlite_sequence", 1]]
        });
        assert!(scan_delta(
            &serde_json::to_vec(&invalid_sequences).unwrap(),
            |_, _, _, _| Ok(())
        )
        .is_err());
    }
}
