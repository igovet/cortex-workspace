//! Versioned local text. Acknowledgements remove only the submitted version.
use super::storage::Storage;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};
pub const LAZY_CHARS: usize = 20_000;
pub const LAZY_MS: u64 = 400;
pub const MAX_TEXT: usize = 1_000_000;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftRecord {
    pub text: String,
    pub version: String,
}
#[derive(Clone, Debug)]
pub struct DraftBinding {
    pub runtime_task_id: Option<String>,
    pub execution_id: Option<String>,
    pub owner_epoch: Option<String>,
    pub session_id: Option<String>,
    pub requirement_revision: Option<String>,
}
pub fn task_scope(
    machine: &str,
    project: &str,
    task: &str,
    execution: Option<&str>,
    binding: Option<&DraftBinding>,
) -> Vec<Option<String>> {
    vec![
        Some(machine.into()),
        Some(project.into()),
        Some(task.into()),
        execution.map(str::to_owned),
        binding.and_then(|b| b.runtime_task_id.clone()),
        binding.and_then(|b| b.owner_epoch.clone()),
        binding.and_then(|b| b.session_id.clone()),
    ]
}
pub fn question_scope(
    base: &[Option<String>],
    decision: &str,
    binding: Option<&DraftBinding>,
) -> Vec<Option<String>> {
    let mut parts = if binding.is_some() {
        base.iter().take(3).cloned().collect()
    } else {
        base.to_vec()
    };
    parts.extend([
        Some("question".into()),
        Some(decision.into()),
        binding.and_then(|b| b.execution_id.clone()),
        binding.and_then(|b| b.owner_epoch.clone()),
        binding.and_then(|b| b.session_id.clone()),
        binding.and_then(|b| b.requirement_revision.clone()),
    ]);
    parts
}
pub struct LocalDrafts<S: Storage> {
    pub storage: S,
    pending: HashMap<String, (DraftRecord, Option<String>, u64)>,
    volatile: HashMap<String, DraftRecord>,
    failures: HashSet<String>,
    removed: HashSet<String>,
    cache: RefCell<VecDeque<(String, Option<Arc<DraftRecord>>)>>,
}
fn valid(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'.' || c == b'-')
}
fn version_key(id: &str, v: &str) -> String {
    format!("{id}:{v}")
}
impl<S: Storage> LocalDrafts<S> {
    pub fn new(storage: S) -> Self {
        Self {
            storage,
            pending: HashMap::new(),
            volatile: HashMap::new(),
            failures: HashSet::new(),
            removed: HashSet::new(),
            cache: RefCell::new(VecDeque::new()),
        }
    }
    pub fn key(namespace: &[String], parts: &[Option<String>]) -> String {
        let mut all: Vec<Option<String>> = namespace.iter().cloned().map(Some).collect();
        all.extend_from_slice(parts);
        format!(
            "cw.unsent-text.v1:{}",
            serde_json::to_string(&all).expect("strings")
        )
    }
    /// Call when another window or pairing operation changes stored drafts.
    pub fn invalidate(&self) {
        self.cache.borrow_mut().clear();
    }
    pub fn read(&self, id: &str) -> Option<Arc<DraftRecord>> {
        {
            let cache = self.cache.borrow();
            if let Some((_, value)) = cache.iter().find(|(key, _)| key == id) {
                return value.clone();
            }
        }
        let loaded = self.load(id).map(Arc::new);
        let mut cache = self.cache.borrow_mut();
        cache.push_back((id.into(), loaded.clone()));
        if cache.len() > 16 {
            cache.pop_front();
        }
        loaded
    }
    fn load(&self, id: &str) -> Option<DraftRecord> {
        if let Some(v) = self.volatile.get(id) {
            return Some(v.clone());
        }
        let version = self.storage.get(id).ok().flatten().filter(|v| valid(v))?;
        if self.removed.contains(&version_key(id, &version)) {
            return None;
        }
        let text = self
            .storage
            .get(&version_key(id, &version))
            .ok()
            .flatten()?;
        if text.is_empty() || text.encode_utf16().count() > MAX_TEXT {
            return None;
        }
        Some(DraftRecord { text, version })
    }
    /// Forget all draft copies belonging to one explicitly forgotten pairing.
    pub fn discard_pairing(&mut self, namespace: &[String]) -> std::io::Result<()> {
        self.invalidate();
        let json = serde_json::to_string(namespace).expect("strings");
        let prefix = format!("cw.unsent-text.v1:{},", &json[..json.len() - 1]);
        for key in self
            .storage
            .keys()?
            .into_iter()
            .filter(|k| k.starts_with(&prefix))
        {
            self.storage.remove(&key)?;
        }
        self.pending.retain(|k, _| !k.starts_with(&prefix));
        self.volatile.retain(|k, _| !k.starts_with(&prefix));
        self.failures.retain(|k| !k.starts_with(&prefix));
        self.removed.retain(|k| !k.starts_with(&prefix));
        Ok(())
    }
    pub fn warning(&self, id: &str) -> bool {
        self.failures.contains(id)
    }
    /// Version must be unique to this edit across all windows.
    pub fn set(
        &mut self,
        id: &str,
        text: String,
        version: String,
        now: u64,
    ) -> Result<(), &'static str> {
        if !valid(&version) {
            return Err("invalid draft version");
        }
        let previous = self.read(id);
        self.invalidate();
        if text.is_empty() {
            if let Some(p) = previous {
                self.confirmed(id, &p.version)
            }
            return Ok(());
        }
        let draft = DraftRecord { text, version };
        let len = draft.text.encode_utf16().count();
        let base = match self.pending.remove(id) {
            Some((_, base, _)) => base,
            None => previous.as_ref().map(|p| p.version.clone()),
        };
        self.volatile.insert(id.into(), draft);
        if len > LAZY_CHARS && len <= MAX_TEXT {
            self.pending.insert(
                id.into(),
                (self.volatile[id].clone(), base, now.saturating_add(LAZY_MS)),
            );
        } else {
            self.pending
                .insert(id.into(), (self.volatile[id].clone(), base, now));
            self.flush(id);
        }
        Ok(())
    }
    /// Flush before dispatch; the returned exact version is the acknowledgement ticket.
    pub fn snapshot(&mut self, id: &str) -> Option<String> {
        let version = self.read(id)?.version.clone();
        self.flush(id);
        Some(version)
    }
    pub fn flush_due(&mut self, now: u64) {
        let ids: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, (_, _, until))| *until <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.flush(&id)
        }
    }
    pub fn flush_all(&mut self) {
        let ids: Vec<_> = self.pending.keys().cloned().collect();
        for id in ids {
            self.flush(&id)
        }
    }
    pub fn flush(&mut self, id: &str) {
        self.invalidate();
        let Some((draft, base, _)) = self.pending.remove(id) else {
            return;
        };
        let key = version_key(id, &draft.version);
        let result = if draft.text.encode_utf16().count() > MAX_TEXT {
            Err(std::io::Error::other("draft too long"))
        } else {
            self.storage
                .set(&key, &draft.text)
                .and_then(|_| self.storage.set(id, &draft.version))
        };
        if result.is_ok() {
            self.volatile.remove(id);
            self.failures.remove(id);
            if let Some(base) = base.filter(|v| v != &draft.version) {
                let _ = self.storage.remove(&version_key(id, &base));
            }
        } else {
            self.failures.insert(id.into());
            let _ = self.storage.remove(&key);
        }
    }
    pub fn confirmed(&mut self, id: &str, version: &str) {
        self.invalidate();
        if self.volatile.get(id).is_some_and(|d| d.version == version) {
            if let Some((_, Some(base), _)) = self.pending.remove(id) {
                let _ = self.storage.remove(&version_key(id, &base));
            }
            self.volatile.remove(id);
        }
        let key = version_key(id, version);
        if self.storage.remove(&key).is_err() {
            self.removed.insert(key);
            self.failures.insert(id.into());
        } else {
            self.removed.remove(&key);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::storage::MemoryStorage;
    #[test]
    fn confirmation_does_not_remove_new_edit() {
        let mut d = LocalDrafts::new(MemoryStorage::default());
        d.set("k", "first".into(), "v1".into(), 0).unwrap();
        d.set("k", "second".into(), "v2".into(), 1).unwrap();
        d.confirmed("k", "v1");
        assert_eq!(d.read("k").unwrap().text, "second");
        d.confirmed("k", "v2");
        assert_eq!(d.read("k"), None);
    }
    #[test]
    fn forgetting_one_pairing_preserves_the_other_and_cancels_pending() {
        let mut d = LocalDrafts::new(MemoryStorage::default());
        let a = LocalDrafts::<MemoryStorage>::key(&["a".into()], &[Some("p".into())]);
        let b = LocalDrafts::<MemoryStorage>::key(&["b".into()], &[Some("p".into())]);
        d.set(&a, "a".into(), "v1".into(), 0).unwrap();
        d.set(&a, "x".repeat(LAZY_CHARS + 1), "v2".into(), 0)
            .unwrap();
        d.set(&b, "b".into(), "v3".into(), 0).unwrap();
        d.discard_pairing(&["a".into()]).unwrap();
        d.flush_all();
        assert_eq!(d.read(&a), None);
        assert_eq!(d.read(&b).unwrap().text, "b");
    }
    #[test]
    fn clearing_a_pending_replacement_does_not_restore_its_base() {
        let mut d = LocalDrafts::new(MemoryStorage::default());
        d.set("k", "base".into(), "v1".into(), 0).unwrap();
        d.set("k", "x".repeat(LAZY_CHARS + 1), "v2".into(), 0)
            .unwrap();
        d.set("k", "".into(), "v3".into(), 0).unwrap();
        assert_eq!(d.read("k"), None);
    }
    #[test]
    fn file_persistence_survives_reopen_and_forget() {
        use crate::persist::storage::FileStorage;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("drafts");
        let key = LocalDrafts::<FileStorage>::key(&["pair".into()], &[Some("project".into())]);
        let mut d = LocalDrafts::new(FileStorage::new(&root).unwrap());
        d.set(&key, "saved".into(), "v1".into(), 0).unwrap();
        drop(d);
        let mut d = LocalDrafts::new(FileStorage::new(&root).unwrap());
        assert_eq!(d.read(&key).unwrap().text, "saved");
        d.discard_pairing(&["pair".into()]).unwrap();
        assert_eq!(d.read(&key), None);
    }
    #[test]
    fn repeated_reads_reuse_the_record_and_external_changes_can_invalidate() {
        let mut d = LocalDrafts::new(MemoryStorage::default());
        d.set("k", "first".into(), "v1".into(), 0).unwrap();
        let a = d.read("k").unwrap();
        let b = d.read("k").unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        d.storage.set("k:v2", "other").unwrap();
        d.storage.set("k", "v2").unwrap();
        assert_eq!(d.read("k").unwrap().text, "first");
        d.invalidate();
        assert_eq!(d.read("k").unwrap().text, "other");
    }
    #[test]
    fn storage_failure_keeps_volatile_text_and_warning() {
        struct Broken;
        impl Storage for Broken {
            fn get(&self, _: &str) -> std::io::Result<Option<String>> {
                Ok(None)
            }
            fn set(&mut self, _: &str, _: &str) -> std::io::Result<()> {
                Err(std::io::Error::other("full"))
            }
            fn remove(&mut self, _: &str) -> std::io::Result<()> {
                Ok(())
            }
            fn keys(&self) -> std::io::Result<Vec<String>> {
                Ok(vec![])
            }
            fn compare_set(&mut self, _: &str, _: Option<&str>, _: &str) -> std::io::Result<bool> {
                Err(std::io::Error::other("full"))
            }
        }
        let mut d = LocalDrafts::new(Broken);
        d.set("k", "hello".into(), "v1".into(), 0).unwrap();
        assert_eq!(d.read("k").unwrap().text, "hello");
        assert!(d.warning("k"));
    }
    #[test]
    fn lazy_flush_and_bounds() {
        let mut d = LocalDrafts::new(MemoryStorage::default());
        d.set("k", "x".repeat(20_001), "v1".into(), 10).unwrap();
        assert_eq!(d.storage.get("k").unwrap(), None);
        d.flush_due(409);
        assert_eq!(d.storage.get("k").unwrap(), None);
        d.flush_due(410);
        assert_eq!(d.storage.get("k").unwrap().as_deref(), Some("v1"));
        assert!(d.set("k", "x".into(), "BAD".into(), 0).is_err());
    }
}
