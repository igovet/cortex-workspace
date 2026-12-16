//! Decode a committed snapshot without creating a SQL catalogue.
use super::*;

/// Validate the part of a batch which is not tied to a particular catalogue.
///
/// `sqlite_sequence` is restored as an exact image.  Do not let a malformed
/// image through the direct (SQL-free) verifier: replay would otherwise fail
/// only after the old generation had already become eligible for cleanup.
pub(super) fn validate_sequences(sequences: &Sequences) -> CoreResult<()> {
    let Some(rows) = sequences else {
        return Ok(());
    };
    let mut names = std::collections::HashSet::with_capacity(rows.len());
    let mut rowids = std::collections::HashSet::with_capacity(rows.len());
    for (rowid, name, _) in rows {
        if *rowid <= 0 || name.is_empty() || !names.insert(name) || !rowids.insert(*rowid) {
            return refuse("unsupported_storage");
        }
    }
    Ok(())
}

pub(super) fn scan_snapshot(
    input: impl Read,
    mut visit: impl FnMut(&str, &[String], Record) -> CoreResult<()>,
) -> CoreResult<Sequences> {
    let mut reader = BufReader::with_capacity(SNAPSHOT_BUFFER, input);
    expect(&mut reader, SNAPSHOT_START)?;
    let mut previous = String::new();
    while reader.fill_buf()?.first() != Some(&b']') {
        if !previous.is_empty() {
            expect(&mut reader, b",")?;
        }
        expect(&mut reader, br#"{"name":"#)?;
        let name = String::deserialize(&mut serde_json::Deserializer::from_reader(&mut reader))
            .map_err(snapshot_error)?;
        if name <= previous {
            return refuse("unsupported_storage");
        }
        expect(&mut reader, br#","columns":"#)?;
        let columns =
            Vec::<String>::deserialize(&mut serde_json::Deserializer::from_reader(&mut reader))
                .map_err(snapshot_error)?;
        if columns.is_empty()
            || columns.iter().any(String::is_empty)
            || columns
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != columns.len()
        {
            return refuse("unsupported_storage");
        }
        expect(&mut reader, br#","touched":[],"rows":["#)?;
        let mut first = true;
        while reader.fill_buf()?.first() != Some(&b']') {
            if !first {
                expect(&mut reader, b",")?;
            }
            let row = read_record(&mut reader)?;
            if row.len() != columns.len() {
                return refuse("unsupported_storage");
            }
            visit(&name, &columns, row)?;
            first = false;
        }
        expect(&mut reader, b"]}")?;
        previous = name;
    }
    expect(&mut reader, SNAPSHOT_SEQUENCES)?;
    let sequences = Sequences::deserialize(&mut serde_json::Deserializer::from_reader(&mut reader))
        .map_err(snapshot_error)?;
    validate_sequences(&sequences)?;
    expect(&mut reader, b"}")?;
    if !reader.fill_buf()?.is_empty() {
        return refuse("unsupported_storage");
    }
    Ok(sequences)
}
