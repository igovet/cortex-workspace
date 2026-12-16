//! An immutable AVL tree per access path. A row is encoded once, separate
//! from the sort keys and the 24-byte branch nodes. A mutation appends only
//! the changed paths and a new root triple. Old cursors pin their own root
//! without locking the writer. A failed SQL transaction publishes no root.
//! Format 14 keeps this file durable beside the database: appends happen only
//! under SQLite's write lock and are synced before the root commits.
mod pages;
use super::Table;
use crate::{CoreError, CoreResult};
use pages::Storage;
use rusqlite::types::Value;
use std::{
    cmp::Ordering,
    fs::File,
    ops::{Bound, RangeBounds},
    sync::{Arc, Mutex},
};

const BAD: CoreError = CoreError::Refused("invalid_history_index");
const ID: usize = 0;
const SEQ: usize = 1;
const IDENT: usize = 2;
const OFFSET: u64 = (1 << 56) - 1;
type Roots = [u64; 3];

pub(crate) struct Index {
    active: Mutex<Active>,
}
struct Active {
    file: Arc<Storage>,
    end: u64,
    baseline: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Scan {
    pub session: Option<String>,
    pub seq: (Bound<i64>, Bound<i64>),
    pub ident: Option<(Bound<String>, Bound<String>)>,
    pub rowid: Option<i64>,
    pub descending: bool,
}
impl Default for Scan {
    fn default() -> Self {
        Self {
            session: None,
            seq: (Bound::Unbounded, Bound::Unbounded),
            ident: None,
            rowid: None,
            descending: false,
        }
    }
}

// Use the first matching member, like json_extract on a legacy object
// containing repeated field names. Malformed JSON has no indexed call.
pub(crate) fn tool_call_id(json: &str) -> Option<String> {
    use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
    struct Call;
    impl<'de> Visitor<'de> for Call {
        type Value = Option<String>;
        fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
            out.write_str("display update")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut first = None;
            while let Some(key) = map.next_key::<String>()? {
                if key == "toolCallId" && first.is_none() {
                    let value = map.next_value::<serde_json::Value>()?;
                    first = Some(value.as_str().map(str::to_owned));
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(first.flatten())
        }
    }
    let mut de = serde_json::Deserializer::from_str(json);
    let id = de.deserialize_map(Call).ok()?;
    de.end().ok()?;
    id
}

// Signed numbers sort in SQLite integer order. Escape NUL so that the
// terminator of a string sorts before every continuation of that string.
fn number(n: i64) -> [u8; 8] {
    (n ^ i64::MIN).to_be_bytes()
}
fn string(key: &mut Vec<u8>, value: &str) {
    for &byte in value.as_bytes() {
        key.push(byte);
        if byte == 0 {
            key.push(255);
        }
    }
    key.extend([0, 0]);
}
fn seq_key(session: &str, seq: i64) -> Vec<u8> {
    let mut key = Vec::new();
    string(&mut key, session);
    key.extend(number(seq));
    key
}
struct Fields<'a> {
    session: &'a str,
    seq: i64,
    ident: Option<String>,
}
impl<'a> Fields<'a> {
    fn new(row: &'a [Value]) -> CoreResult<Self> {
        use Value::{Integer, Text};
        match row {
            [Integer(_), Text(session), Integer(seq), _, _, _, message, _] => Ok(Self {
                session,
                seq: *seq,
                ident: match message {
                    Text(id) => Some(id.clone()),
                    _ => None,
                },
            }),
            [Text(session), Integer(seq), update, _] => Ok(Self {
                session,
                seq: *seq,
                ident: match update {
                    Text(body) => tool_call_id(body),
                    _ => None,
                },
            }),
            _ => Err(BAD),
        }
    }
    fn keys(&self, id: i64) -> Vec<Vec<u8>> {
        let mut keys = vec![number(id).to_vec(), seq_key(self.session, self.seq)];
        if let Some(ident) = &self.ident {
            let mut key = Vec::new();
            string(&mut key, self.session);
            string(&mut key, ident);
            key.extend(number(self.seq));
            keys.push(key);
        }
        keys
    }
}

fn size(n: usize) -> CoreResult<[u8; 4]> {
    Ok(u32::try_from(n).map_err(|_| BAD)?.to_le_bytes())
}
fn encode(row: &[Value]) -> CoreResult<Vec<u8>> {
    let mut buf = Vec::new();
    for cell in row {
        match cell {
            Value::Null => buf.push(0),
            Value::Integer(n) => {
                buf.push(1);
                buf.extend(n.to_le_bytes());
            }
            Value::Real(n) => {
                buf.push(2);
                buf.extend(n.to_le_bytes());
            }
            Value::Text(s) => {
                buf.push(3);
                buf.extend(size(s.len())?);
                buf.extend(s.as_bytes());
            }
            Value::Blob(b) => {
                buf.push(4);
                buf.extend(size(b.len())?);
                buf.extend(b);
            }
        }
    }
    Ok(buf)
}
fn take<const N: usize>(data: &mut &[u8]) -> CoreResult<[u8; N]> {
    let (a, b) = data.split_first_chunk::<N>().ok_or(BAD)?;
    *data = b;
    Ok(*a)
}
fn decode(mut data: &[u8]) -> CoreResult<Vec<Value>> {
    let mut row = Vec::with_capacity(8);
    while !data.is_empty() && row.len() < 8 {
        row.push(match take::<1>(&mut data)?[0] {
            0 => Value::Null,
            1 => Value::Integer(i64::from_le_bytes(take(&mut data)?)),
            2 => Value::Real(f64::from_le_bytes(take(&mut data)?)),
            tag @ (3 | 4) => {
                let len = u32::from_le_bytes(take(&mut data)?) as usize;
                let (bytes, rest) = data.split_at_checked(len).ok_or(BAD)?;
                data = rest;
                if tag == 3 {
                    Value::Text(String::from_utf8(bytes.to_vec()).map_err(|_| BAD)?)
                } else {
                    Value::Blob(bytes.to_vec())
                }
            }
            _ => return Err(BAD),
        });
    }
    if !data.is_empty() || !matches!(row.len(), 4 | 8) {
        return Err(BAD);
    }
    Ok(row)
}

// Node references encode the height in the top byte. A nonempty reference
// has strictly taller height than either child, bounding traversal.
fn height(link: u64) -> i16 {
    (link >> 56) as i16
}
#[derive(Clone, Copy)]
struct Node {
    at: u64,
    entry: u64,
    children: [u64; 2],
}
struct Entry {
    row: u64,
    id: i64,
    key: Vec<u8>,
}
struct Tree {
    file: Arc<Storage>,
    end: u64,
    bootstrap: bool,
}
impl Tree {
    fn read<const N: usize>(&self, at: u64) -> CoreResult<[u8; N]> {
        self.check(at, N)?;
        let mut data = [0; N];
        self.file.read_exact_at(&mut data, at)?;
        Ok(data)
    }
    fn check(&self, at: u64, len: usize) -> CoreResult<()> {
        if at == 0 || at > self.end || self.end - at < len as u64 {
            return Err(BAD);
        }
        Ok(())
    }
    fn bytes(&self, at: u64, len: usize) -> CoreResult<Vec<u8>> {
        self.check(at, len)?;
        let mut buf = vec![0; len];
        self.file.read_exact_at(&mut buf, at)?;
        Ok(buf)
    }
    fn append(&mut self, data: &[u8]) -> CoreResult<u64> {
        let at = self.end;
        let end = at
            .checked_add(data.len() as u64)
            .filter(|v| *v <= OFFSET)
            .ok_or(BAD)?;
        self.file.write_all_at(data, at)?;
        self.end = end;
        Ok(at)
    }
    fn triple(&self, at: u64) -> CoreResult<Roots> {
        let buf = self.read::<24>(at)?;
        let mut data = buf.as_slice();
        Ok([
            u64::from_le_bytes(take(&mut data)?),
            u64::from_le_bytes(take(&mut data)?),
            u64::from_le_bytes(take(&mut data)?),
        ])
    }
    fn write_triple(&mut self, cells: Roots) -> CoreResult<u64> {
        let mut buf = [0; 24];
        for (out, n) in buf.chunks_exact_mut(8).zip(cells) {
            out.copy_from_slice(&n.to_le_bytes());
        }
        self.append(&buf)
    }
    fn roots(&self, root: u64) -> CoreResult<Roots> {
        if root == 0 {
            return Ok([0; 3]);
        }
        let roots = self.triple(root)?;
        if roots.iter().any(|r| r & OFFSET >= root) {
            return Err(BAD);
        }
        Ok(roots)
    }
    fn node(&self, link: u64) -> CoreResult<Node> {
        let at = link & OFFSET;
        let [entry, left, right] = self.triple(at)?;
        if height(link) > 96
            || height(link) != height(left).max(height(right)) + 1
            || (height(left) - height(right)).abs() > 1
        {
            return Err(BAD);
        }
        Ok(Node {
            at,
            entry,
            children: [left, right],
        })
    }
    fn entry(&self, at: u64) -> CoreResult<Entry> {
        let header = self.read::<20>(at)?;
        let mut buf = header.as_slice();
        let row = u64::from_le_bytes(take(&mut buf)?);
        let id = i64::from_le_bytes(take(&mut buf)?);
        let len = u32::from_le_bytes(take(&mut buf)?) as usize;
        if row >= at {
            return Err(BAD);
        }
        Ok(Entry {
            row,
            id,
            key: self.bytes(at + 20, len)?,
        })
    }
    fn row(&self, at: u64) -> CoreResult<Vec<Value>> {
        let len = u32::from_le_bytes(self.read(at)?) as usize;
        decode(&self.bytes(at + 4, len)?)
    }
    fn find(&self, mut link: u64, key: &[u8]) -> CoreResult<Option<Entry>> {
        while link != 0 {
            let node = self.node(link)?;
            let entry = self.entry(node.entry)?;
            link = match key.cmp(&entry.key) {
                Ordering::Less => node.children[0],
                Ordering::Greater => node.children[1],
                Ordering::Equal => return Ok(Some(entry)),
            }
        }
        Ok(None)
    }

    fn link(&mut self, node: Node) -> CoreResult<u64> {
        let [left, right] = node.children;
        let h = height(left).max(height(right)) + 1;
        if h > 96 || (height(left) - height(right)).abs() > 1 {
            return Err(BAD);
        }
        let at = if self.bootstrap && node.at != 0 {
            let mut buf = [0; 24];
            for (out, n) in buf.chunks_exact_mut(8).zip([node.entry, left, right]) {
                out.copy_from_slice(&n.to_le_bytes());
            }
            self.file.write_all_at(&buf, node.at)?;
            node.at
        } else {
            self.write_triple([node.entry, left, right])?
        };
        Ok(at | ((h as u64) << 56))
    }

    fn balanced(&mut self, mut parent: Node) -> CoreResult<u64> {
        let diff = height(parent.children[0]) - height(parent.children[1]);
        if diff.abs() <= 1 {
            return self.link(parent);
        }
        let heavy = usize::from(diff < 0);
        let light = 1 - heavy;
        let mut child = self.node(parent.children[heavy])?;
        if height(child.children[light]) > height(child.children[heavy]) {
            // Inner grandchild becomes the new parent (double rotation).
            let mut pivot = self.node(child.children[light])?;
            child.children[light] = pivot.children[heavy];
            parent.children[heavy] = pivot.children[light];
            pivot.children[heavy] = self.link(child)?;
            pivot.children[light] = self.link(parent)?;
            self.link(pivot)
        } else {
            parent.children[heavy] = child.children[light];
            child.children[light] = self.link(parent)?;
            self.link(child)
        }
    }

    fn remove_first(&mut self, link: u64) -> CoreResult<(u64, u64)> {
        let mut node = self.node(link)?;
        if node.children[0] == 0 {
            return Ok((node.entry, node.children[1]));
        }
        let (entry, next) = self.remove_first(node.children[0])?;
        node.children[0] = next;
        Ok((entry, self.balanced(node)?))
    }

    fn change(
        &mut self,
        link: u64,
        key: &[u8],
        entry: Option<u64>,
        replace: bool,
    ) -> CoreResult<u64> {
        if link == 0 {
            return self.link(Node {
                at: 0,
                entry: entry.ok_or(BAD)?,
                children: [0; 2],
            });
        }
        let mut node = self.node(link)?;
        match key.cmp(&self.entry(node.entry)?.key) {
            Ordering::Equal => {
                if let Some(entry) = entry {
                    if !replace {
                        return Err(CoreError::Refused("duplicate_history_key"));
                    }
                    node.entry = entry
                } else if node.children[1] == 0 {
                    return Ok(node.children[0]);
                } else if node.children[0] == 0 {
                    return Ok(node.children[1]);
                } else {
                    let (first, next) = self.remove_first(node.children[1])?;
                    node.entry = first;
                    node.children[1] = next;
                }
            }
            order => {
                let side = usize::from(order == Ordering::Greater);
                let changed = self.change(node.children[side], key, entry, replace)?;
                // During initial replay the child may already have been
                // updated in place without changing its height or location.
                if changed == node.children[side] {
                    return Ok(link);
                }
                node.children[side] = changed;
            }
        }
        self.balanced(node)
    }

    fn modify(
        &mut self,
        root: u64,
        id: i64,
        row: Option<&[Value]>,
        insert: bool,
    ) -> CoreResult<u64> {
        let mut roots = self.roots(root)?;
        // An INSERT checks rowid, session sequence and identity keys on
        // their existing search paths. No preliminary lookups are needed.
        let old = if insert {
            None
        } else {
            self.find(roots[ID], &number(id))?
        };
        let mut old_keys = Vec::new();
        let keys = match row {
            Some(row) => Fields::new(row)?.keys(id),
            None => Vec::new(),
        };
        if let Some(old) = old {
            let previous = self.row(old.row)?;
            if Some(previous.as_slice()) == row {
                return Ok(root);
            }
            old_keys = Fields::new(&previous)?.keys(id);
            for (i, key) in old_keys.iter().enumerate() {
                if keys.get(i) != Some(key) {
                    roots[i] = self.change(roots[i], key, None, false)?;
                }
            }
        } else if row.is_none() {
            return Ok(root);
        }
        if let Some(row) = row {
            let body = encode(row)?;
            let locator = self.append(&size(body.len())?)?;
            self.append(&body)?;
            for (i, key) in keys.iter().enumerate() {
                let mut header = Vec::with_capacity(20 + key.len());
                header.extend(locator.to_le_bytes());
                header.extend(id.to_le_bytes());
                header.extend(size(key.len())?);
                header.extend(key);
                let entry = self.append(&header)?;
                roots[i] = self.change(roots[i], key, Some(entry), old_keys.get(i) == Some(key))?;
            }
        }
        if roots == [0; 3] {
            Ok(0)
        } else {
            self.write_triple(roots)
        }
    }
}

impl Index {
    pub(crate) fn new(file: File) -> CoreResult<Self> {
        if file.metadata()?.len() != 0 {
            return Err(BAD);
        }
        Ok(Self {
            active: Mutex::new(Active {
                file: Arc::new(Storage::new(file)),
                end: 1,
                baseline: 1,
            }),
        })
    }
    /// Open the durable index of a format-14 store. Bytes beyond the last
    /// committed root are unreachable garbage from a failed transaction.
    pub(crate) fn open(file: File) -> CoreResult<Self> {
        let end = file.metadata()?.len().max(1);
        Ok(Self {
            active: Mutex::new(Active {
                file: Arc::new(Storage::new(file)),
                end,
                baseline: end,
            }),
        })
    }
    pub(crate) fn sync(&self) -> CoreResult<()> {
        let file = self.active.lock().map_err(|_| BAD)?.file.clone();
        file.sync()
    }
    // Another connection or process may have appended under its own write
    // transaction. Never write over, or bound reads below, the file end.
    fn refresh(active: &mut Active) -> CoreResult<()> {
        if !active.file.active() {
            active.end = active.end.max(active.file.len()?);
        }
        Ok(())
    }
    // Only the first replay on an unpublished scratch projection may reuse
    // nodes. A failure during this phase discards the entire scratch file.
    pub(crate) fn begin_bootstrap(&self) {
        if let Ok(active) = self.active.lock() {
            if active.end == 1 {
                active.file.begin();
            }
        }
    }
    pub(crate) fn finish_bootstrap(&self) -> CoreResult<()> {
        let mut active = self.active.lock().map_err(|_| BAD)?;
        active.file.finish(active.end)?;
        active.baseline = active.end;
        Ok(())
    }
    fn snapshot(&self) -> CoreResult<Tree> {
        let mut active = self.active.lock().map_err(|_| BAD)?;
        Self::refresh(&mut active)?;
        Ok(Tree {
            file: active.file.clone(),
            end: active.end,
            bootstrap: false,
        })
    }
    fn modify(&self, root: u64, id: i64, row: Option<&[Value]>, insert: bool) -> CoreResult<u64> {
        let mut active = self.active.lock().map_err(|_| BAD)?;
        Self::refresh(&mut active)?;
        let mut tree = Tree {
            file: active.file.clone(),
            end: active.end,
            bootstrap: active.file.active(),
        };
        let result = tree.modify(root, id, row, insert)?;
        active.end = tree.end;
        Ok(result)
    }
    // Include bytes left beyond the successful end by a failed operation.
    pub(in crate::store) fn usage(&self) -> CoreResult<(u64, u64)> {
        let active = self.active.lock().map_err(|_| BAD)?;
        Ok((active.baseline, active.file.len()?))
    }

    // Only under the exclusive access and file-state fences. Hold the
    // existing append mutex over the root commit; there are no fallible
    // steps between a successful commit and installing its matching file.
    pub(in crate::store) fn replace(
        &self,
        next: Index,
        commit: impl FnOnce() -> CoreResult<()>,
    ) -> CoreResult<()> {
        let next = next.active.into_inner().map_err(|_| BAD)?;
        if next.file.active() {
            return Err(BAD);
        }
        let mut active = self.active.lock().map_err(|_| BAD)?;
        commit()?;
        *active = next;
        Ok(())
    }
    pub(crate) fn put(&self, root: u64, table: Table, id: i64, row: &[Value]) -> CoreResult<u64> {
        self.validate(table, id, row)?;
        self.modify(root, id, Some(row), false)
    }
    pub(crate) fn insert(
        &self,
        root: u64,
        table: Table,
        id: i64,
        row: &[Value],
    ) -> CoreResult<u64> {
        self.validate(table, id, row)?;
        self.modify(root, id, Some(row), true)
    }
    fn validate(&self, table: Table, id: i64, row: &[Value]) -> CoreResult<()> {
        match table {
            Table::Transcript if row.len() == 8 && row[0] == Value::Integer(id) => (),
            Table::Updates if row.len() == 4 => (),
            _ => return Err(BAD),
        }
        Ok(())
    }
    pub(crate) fn delete(&self, root: u64, id: i64) -> CoreResult<u64> {
        self.modify(root, id, None, false)
    }
    pub(crate) fn get(&self, root: u64, id: i64) -> CoreResult<Option<Vec<Value>>> {
        let tree = self.snapshot()?;
        tree.find(tree.roots(root)?[ID], &number(id))?
            .map(|e| tree.row(e.row))
            .transpose()
    }
    pub(crate) fn lookup(&self, root: u64, session: &str, seq: i64) -> CoreResult<Option<i64>> {
        let tree = self.snapshot()?;
        Ok(tree
            .find(tree.roots(root)?[SEQ], &seq_key(session, seq))?
            .map(|e| e.id))
    }
    pub(crate) fn max_id(&self, root: u64) -> CoreResult<Option<i64>> {
        let tree = self.snapshot()?;
        let mut link = tree.roots(root)?[ID];
        while link != 0 {
            let node = tree.node(link)?;
            link = node.children[1];
            if link == 0 {
                return Ok(Some(tree.entry(node.entry)?.id));
            }
        }
        Ok(None)
    }
    pub(crate) fn cursor(&self, root: u64, scan: Scan) -> CoreResult<Cursor> {
        let tree = self.snapshot()?;
        let (order, lower, upper) = scan.bounds();
        let link = tree.roots(root)?[order];
        let mut cursor = Cursor {
            file: tree.file,
            end: tree.end,
            stack: Vec::new(),
            scan,
            lower,
            upper,
        };
        cursor.seek(link)?;
        Ok(cursor)
    }
}

type Limit = Bound<Vec<u8>>;

fn sequence_limit(prefix: &[u8], bound: &Bound<i64>, lower: bool) -> Limit {
    let n = match bound {
        Bound::Included(n) | Bound::Excluded(n) => *n,
        Bound::Unbounded if lower => i64::MIN,
        Bound::Unbounded => i64::MAX,
    };
    let mut key = prefix.to_vec();
    key.extend(number(n));
    if matches!(bound, Bound::Excluded(_)) {
        Bound::Excluded(key)
    } else {
        Bound::Included(key)
    }
}
fn ident_limit(prefix: &[u8], bound: &Bound<String>, lower: bool) -> Limit {
    let mut key = prefix.to_vec();
    match bound {
        Bound::Unbounded => {
            // A session ends in two zero bytes. Incrementing its last byte
            // gives a strict upper bound for all identities in that session.
            if lower {
                Bound::Included(key)
            } else {
                *key.last_mut().unwrap() = 1;
                Bound::Excluded(key)
            }
        }
        Bound::Included(value) | Bound::Excluded(value) => {
            string(&mut key, value);
            let excluded = matches!(bound, Bound::Excluded(_));
            key.extend(number(if lower != excluded {
                i64::MIN
            } else {
                i64::MAX
            }));
            if excluded {
                Bound::Excluded(key)
            } else {
                Bound::Included(key)
            }
        }
    }
}
impl Scan {
    fn bounds(&self) -> (usize, Limit, Limit) {
        if let Some(id) = self.rowid {
            let key = Bound::Included(number(id).to_vec());
            return (ID, key.clone(), key);
        }
        let Some(session) = &self.session else {
            return (ID, Bound::Unbounded, Bound::Unbounded);
        };
        let mut prefix = Vec::new();
        string(&mut prefix, session);
        if let (Bound::Included(lo), Bound::Included(hi)) = self.seq {
            if lo == hi {
                let key = Bound::Included(seq_key(session, lo));
                return (SEQ, key.clone(), key);
            }
        }
        let order = if let Some((lo, hi)) = &self.ident {
            match (lo, hi) {
                (Bound::Included(a), Bound::Included(b)) if a == b => string(&mut prefix, a),
                _ => {
                    return (
                        IDENT,
                        ident_limit(&prefix, lo, true),
                        ident_limit(&prefix, hi, false),
                    )
                }
            }
            IDENT
        } else {
            SEQ
        };
        (
            order,
            sequence_limit(&prefix, &self.seq.0, true),
            sequence_limit(&prefix, &self.seq.1, false),
        )
    }
    fn matches(&self, id: i64, row: &[Value]) -> CoreResult<bool> {
        if self.rowid.is_some_and(|wanted| wanted != id) {
            return Ok(false);
        }
        if self.ident.is_none() {
            // Ordered exports and ordinary sequence pages need no JSON.
            let offset = usize::from(row.len() == 8);
            let (Value::Text(session), Value::Integer(seq)) = (&row[offset], &row[offset + 1])
            else {
                return Err(BAD);
            };
            return Ok(self.session.as_ref().is_none_or(|s| s == session) && self.seq.contains(seq));
        }
        let fields = Fields::new(row)?;
        Ok(self.session.as_ref().is_none_or(|s| s == fields.session)
            && self.seq.contains(&fields.seq)
            && self
                .ident
                .as_ref()
                .is_none_or(|bounds| fields.ident.is_some_and(|id| bounds.contains(&id))))
    }
}

pub(crate) struct Cursor {
    file: Arc<Storage>,
    end: u64,
    scan: Scan,
    lower: Limit,
    upper: Limit,
    stack: Vec<(u64, u64, i64)>,
}
impl Cursor {
    // At most one deferred sibling per tree level; never hold its key or
    // body while paging, even for an unbounded snapshot export.
    fn seek(&mut self, mut link: u64) -> CoreResult<()> {
        let tree = Tree {
            file: self.file.clone(),
            end: self.end,
            bootstrap: false,
        };
        let first = usize::from(self.scan.descending);
        while link != 0 {
            let node = tree.node(link)?;
            let entry = tree.entry(node.entry)?;
            let below = match &self.lower {
                Bound::Included(k) => &entry.key < k,
                Bound::Excluded(k) => &entry.key <= k,
                Bound::Unbounded => false,
            };
            let above = match &self.upper {
                Bound::Included(k) => &entry.key > k,
                Bound::Excluded(k) => &entry.key >= k,
                Bound::Unbounded => false,
            };
            link = if below {
                node.children[1]
            } else if above {
                node.children[0]
            } else {
                self.stack
                    .push((node.children[1 - first], entry.row, entry.id));
                node.children[first]
            };
        }
        Ok(())
    }
    pub(crate) fn next(&mut self) -> CoreResult<Option<(i64, Vec<Value>)>> {
        while let Some((next, at, id)) = self.stack.pop() {
            self.seek(next)?;
            let row = Tree {
                file: self.file.clone(),
                end: self.end,
                bootstrap: false,
            }
            .row(at)?;
            if self.scan.matches(id, &row)? {
                return Ok(Some((id, row)));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::journal::tests::Scratch;
    use std::{fs::OpenOptions, ops::Bound::*};

    fn new_index(root: &Scratch) -> CoreResult<Index> {
        Index::new(
            OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(root.0.join("display"))?,
        )
    }
    fn update(session: &str, seq: i64, id: &str) -> Vec<Value> {
        vec![
            Value::Text(session.to_owned()),
            Value::Integer(seq),
            Value::Text(serde_json::json!({"toolCallId":id}).to_string()),
            Value::Text("now".into()),
        ]
    }
    fn ids(mut cursor: Cursor) -> CoreResult<Vec<i64>> {
        let mut result = Vec::new();
        while let Some((id, _)) = cursor.next()? {
            result.push(id)
        }
        Ok(result)
    }

    #[test]
    fn bootstrap_flushes_displaced_pages_and_releases_cache() -> CoreResult<()> {
        let scratch = Scratch::new();
        let index = new_index(&scratch)?;
        index.begin_bootstrap();
        let mut root = 0;
        for id in 0..192 {
            let mut row = update("s", id, "activity");
            row[2] = Value::Text("x".repeat(8193));
            root = index.insert(root, Table::Updates, id, &row)?;
        }
        let check = || -> CoreResult<()> {
            for id in [0, 191, 1, 65, 112] {
                assert_eq!(index.lookup(root, "s", id)?, Some(id));
                assert_eq!(
                    index.get(root, id)?.unwrap()[2],
                    Value::Text("x".repeat(8193))
                );
            }
            Ok(())
        };
        check()?;
        index.finish_bootstrap()?;
        assert!(!index.snapshot()?.file.active());
        check()
    }

    #[test]
    fn bootstrap_balances_three_orders_and_published_roots_survive_edits() -> CoreResult<()> {
        let scratch = Scratch::new();
        let index = new_index(&scratch)?;
        index.begin_bootstrap();
        let mut root = 0;
        // A permutation to exercise inner as well as outer rotations.
        for n in 0..257 {
            let id = n * 103 % 257;
            let row = update("s", 256 - id, &format!("c:{}", id % 5));
            root = index.insert(root, Table::Updates, id, &row)?;
        }
        index.finish_bootstrap()?;
        assert_eq!(index.max_id(root)?, Some(256));
        assert!(index
            .insert(root, Table::Updates, 1000, &update("s", 6, "conflict"))
            .is_err());
        assert!(index
            .insert(root, Table::Updates, 250, &update("s", 300, "conflict"))
            .is_err());
        assert_eq!(index.lookup(root, "s", 6)?, Some(250));
        assert_eq!(
            ids(index.cursor(root, Scan::default())?)?,
            (0..257).collect::<Vec<_>>()
        );
        let seq = Scan {
            session: Some("s".into()),
            seq: (Excluded(5), Included(10)),
            descending: true,
            ..Scan::default()
        };
        let snapshot = index.cursor(root, seq.clone())?;
        let call = Scan {
            session: Some("s".into()),
            ident: Some((Included("c:2".into()), Included("c:2".into()))),
            ..Scan::default()
        };
        assert_eq!(
            ids(index.cursor(root, call)?)?,
            (0..257).rev().filter(|n| n % 5 == 2).collect::<Vec<_>>()
        );
        assert!(index
            .put(root, Table::Updates, 900, &update("s", 6, "conflict"))
            .is_err());
        let moved = index.put(root, Table::Updates, 250, &update("t", 9, "new"))?;
        assert_eq!(index.lookup(moved, "s", 6)?, None);
        assert_eq!(index.lookup(moved, "t", 9)?, Some(250));
        assert_eq!(index.lookup(root, "s", 6)?, Some(250));
        assert_eq!(ids(index.cursor(moved, seq)?)?, vec![246, 247, 248, 249]);
        let mut empty = moved;
        for n in 0..257 {
            empty = index.delete(empty, n * 17 % 257)?;
        }
        assert_eq!(empty, 0);
        assert_eq!(ids(snapshot)?, vec![246, 247, 248, 249, 250]);
        assert_eq!(index.get(moved, 250)?, Some(update("t", 9, "new")));
        Ok(())
    }

    #[test]
    fn session_and_identity_ranges_keep_binary_order_and_signed_endpoints() -> CoreResult<()> {
        let scratch = Scratch::new();
        let index = new_index(&scratch)?;
        let mut root = 0;
        for (id, session, seq, call) in [
            (-1, "s", i64::MAX, "a"),
            (0, "s", 0, "a\0"),
            (1, "s", i64::MIN, "b"),
            (2, "s\0", 10, "a"),
            (3, "s", 7, "b\0"),
            (4, "s", 4, "b"),
        ] {
            root = index.put(root, Table::Updates, id, &update(session, seq, call))?
        }
        let scan = Scan {
            session: Some("s".into()),
            ..Scan::default()
        };
        assert_eq!(ids(index.cursor(root, scan.clone())?)?, [1, 0, 4, 3, -1]);
        let by_name = Scan {
            ident: Some((Excluded("a".into()), Included("b".into()))),
            ..scan.clone()
        };
        assert_eq!(ids(index.cursor(root, by_name)?)?, [0, 1, 4]);
        let after = Scan {
            ident: Some((Excluded("b".into()), Unbounded)),
            ..scan.clone()
        };
        assert_eq!(ids(index.cursor(root, after)?)?, [3]);
        let between = Scan {
            seq: (Excluded(i64::MIN), Excluded(i64::MAX)),
            ..scan
        };
        assert_eq!(ids(index.cursor(root, between)?)?, [0, 4, 3]);
        assert_eq!(
            tool_call_id(r#"{"toolCallId":"a","toolCallId":"b"}"#).as_deref(),
            Some("a")
        );
        assert_eq!(tool_call_id(r#"{"toolCallId":"a"} ! "#), None);
        Ok(())
    }

    #[test]
    fn transcript_replacement_removes_old_message_identity_and_preserves_history() -> CoreResult<()>
    {
        let scratch = Scratch::new();
        let index = new_index(&scratch)?;
        let mut row = vec![
            Value::Integer(1),
            Value::Text("session".into()),
            Value::Integer(2),
            Value::Text("agent_message".into()),
            Value::Text("journal pointer".into()),
            Value::Null,
            Value::Text("worker:message".into()),
            Value::Text("now".into()),
        ];
        let before = index.put(0, Table::Transcript, 1, &row)?;
        row[6] = Value::Null;
        let after = index.put(before, Table::Transcript, 1, &row)?;
        let scan = Scan {
            session: Some("session".into()),
            ident: Some((Included("worker:".into()), Excluded("worker;".into()))),
            ..Scan::default()
        };
        assert_eq!(ids(index.cursor(before, scan.clone())?)?, [1]);
        assert!(ids(index.cursor(after, scan)?)?.is_empty());
        assert_eq!(index.get(after, 1)?, Some(row));
        Ok(())
    }
}
