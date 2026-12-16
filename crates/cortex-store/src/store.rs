use crate::fsutil::*;
use crate::home::Home;
use cortex_domain::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Legacy settings files copied from `~/.config/cortex` (never `secrets/` or backups).
pub const LEGACY_FILES: [&str; 7] = [
    "routing.json",
    "routing-profiles.json",
    "defaults.json",
    "connections.json",
    "auxiliary-models.json",
    "model-availability.json",
    "mcp-servers.json",
];

#[derive(Debug, Clone)]
pub struct FileStore {
    home: Home,
}

fn io_err(e: io::Error) -> PortError {
    PortError::Io(e.to_string())
}

fn read_json<T: DeserializeOwned>(p: &Path) -> PortResult<Option<T>> {
    match fs::read(p) {
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| PortError::Corrupt(format!("{}: {e}", p.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(e)),
    }
}

fn write_json_p<T: Serialize>(p: &Path, v: &T) -> PortResult<()> {
    write_json(p, v).map_err(io_err)
}

fn locked<T>(dir: &Path, f: impl FnOnce() -> PortResult<T>) -> PortResult<T> {
    with_lock(dir, f).map_err(io_err)?
}

/// Reads a JSONL file; an unparsable *last* line (torn write) is ignored.
fn read_jsonl<T: DeserializeOwned>(p: &Path) -> PortResult<Vec<T>> {
    let text = match fs::read_to_string(p) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(io_err(e)),
    };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut out = Vec::with_capacity(lines.len());
    for (i, l) in lines.iter().enumerate() {
        match serde_json::from_str(l) {
            Ok(v) => out.push(v),
            Err(_) if i + 1 == lines.len() => {}
            Err(e) => return Err(PortError::Corrupt(format!("{} line {}: {e}", p.display(), i + 1))),
        }
    }
    Ok(out)
}

fn append_json<T: Serialize>(p: &Path, v: &T) -> PortResult<()> {
    let line = serde_json::to_string(v).map_err(|e| PortError::Corrupt(e.to_string()))?;
    append_line(p, &line).map_err(io_err)
}

impl FileStore {
    pub fn new(home: Home) -> Self {
        Self { home }
    }
    pub fn home(&self) -> &Home {
        &self.home
    }

    fn task_dir(&self, at: &TaskRef) -> PortResult<PathBuf> {
        self.home
            .find_task_dir(at)
            .filter(|d| d.join("task.json").is_file())
            .ok_or_else(|| PortError::NotFound(format!("task {}", at.task)))
    }

    // ---- settings -------------------------------------------------------------------------

    fn cfg(&self, name: &str) -> PathBuf {
        self.home.config_dir().join(name)
    }
    fn load_cfg<T: DeserializeOwned>(&self, name: &str, empty: Value) -> PortResult<T> {
        match read_json(&self.cfg(name))? {
            Some(v) => Ok(v),
            None => serde_json::from_value(empty).map_err(|e| PortError::Corrupt(e.to_string())),
        }
    }

    /// Copy the legacy settings files from `src_dir` (normally `~/.config/cortex`) into
    /// `<home>/config/` when not already present. Returns the names copied.
    /// Only the whitelisted files are copied: never `secrets/`, backups or lock files.
    pub fn import_from_legacy(&self, src_dir: &Path) -> PortResult<Vec<String>> {
        let dst = self.home.config_dir();
        fs::create_dir_all(&dst).map_err(io_err)?;
        let mut copied = vec![];
        for name in LEGACY_FILES {
            let (from, to) = (src_dir.join(name), dst.join(name));
            if to.exists() || !from.is_file() {
                continue;
            }
            write_atomic(&to, &fs::read(&from).map_err(io_err)?).map_err(io_err)?;
            copied.push(name.to_string());
        }
        Ok(copied)
    }
}

impl ProjectRepo for FileStore {
    fn create(&self, p: &Project) -> PortResult<()> {
        let projects = self.home.projects_dir();
        locked(&projects, || {
            if self.home.find_project_dir(p.id()).is_some() {
                return Err(PortError::AlreadyExists(p.id().to_string()));
            }
            let dir = projects.join(format!("{}-{}", slug(p.name()), Home::project_hash(p.id())));
            write_json_p(&dir.join("project.json"), p)
        })
    }
    fn list(&self) -> PortResult<Vec<Project>> {
        let mut out = vec![];
        let rd = match fs::read_dir(self.home.projects_dir()) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(io_err(e)),
        };
        for e in rd {
            let path = e.map_err(io_err)?.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(p) = read_json::<Project>(&path.join("project.json"))? {
                out.push(p);
            }
        }
        out.sort_by_key(|p| p.created_at());
        Ok(out)
    }
    fn get(&self, id: &ProjectId) -> PortResult<Option<Project>> {
        match self.home.find_project_dir(id) {
            Some(d) => read_json(&d.join("project.json")),
            None => Ok(None),
        }
    }
}

impl TaskRepo for FileStore {
    fn create(&self, t: &Task) -> PortResult<()> {
        let pdir = self.home.find_project_dir(t.project_id()).ok_or_else(|| PortError::NotFound(format!("project {}", t.project_id())))?;
        let dir = Home::task_dir_in(&pdir, t.id());
        locked(&dir, || {
            if dir.join("task.json").exists() {
                return Err(PortError::AlreadyExists(t.id().to_string()));
            }
            write_json_p(&dir.join("task.json"), t)
        })
    }
    fn get(&self, at: &TaskRef) -> PortResult<Option<Task>> {
        match self.home.find_task_dir(at) {
            Some(d) => read_json(&d.join("task.json")),
            None => Ok(None),
        }
    }
    fn list(&self, project: &ProjectId) -> PortResult<Vec<Task>> {
        let Some(pdir) = self.home.find_project_dir(project) else { return Ok(vec![]) };
        let mut out = vec![];
        if let Ok(rd) = fs::read_dir(pdir.join("tasks")) {
            for e in rd {
                let path = e.map_err(io_err)?.path();
                if !path.is_dir() {
                    continue;
                }
                if let Some(t) = read_json::<Task>(&path.join("task.json"))? {
                    out.push(t);
                }
            }
        }
        out.sort_by_key(|t| t.created_at());
        Ok(out)
    }
    fn update(&self, at: &TaskRef, f: Mutation<Task>) -> PortResult<Task> {
        let dir = self.task_dir(at)?;
        locked(&dir, || {
            let mut t: Task = read_json(&dir.join("task.json"))?.ok_or_else(|| PortError::NotFound(format!("task {}", at.task)))?;
            f(&mut t)?;
            write_json_p(&dir.join("task.json"), &t)?;
            Ok(t)
        })
    }
}

impl NodeRepo for FileStore {
    fn put(&self, at: &TaskRef, n: &Node) -> PortResult<()> {
        let dir = self.task_dir(at)?;
        locked(&dir, || write_json_p(&dir.join("nodes").join(format!("{}.json", n.id())), n))
    }
    fn get(&self, at: &TaskRef, id: &NodeId) -> PortResult<Option<Node>> {
        match self.home.find_task_dir(at) {
            Some(d) => read_json(&d.join("nodes").join(format!("{id}.json"))),
            None => Ok(None),
        }
    }
    fn list(&self, at: &TaskRef) -> PortResult<Vec<Node>> {
        let Some(d) = self.home.find_task_dir(at) else { return Ok(vec![]) };
        let mut out = vec![];
        for p in list_files(&d.join("nodes"), "json").map_err(io_err)? {
            if let Some(n) = read_json::<Node>(&p)? {
                out.push(n);
            }
        }
        out.sort_by_key(|n| n.order());
        Ok(out)
    }
    fn update(&self, at: &TaskRef, id: &NodeId, f: Mutation<Node>) -> PortResult<Node> {
        let dir = self.task_dir(at)?;
        let path = dir.join("nodes").join(format!("{id}.json"));
        locked(&dir, || {
            let mut n: Node = read_json(&path)?.ok_or_else(|| PortError::NotFound(format!("node {id}")))?;
            f(&mut n)?;
            write_json_p(&path, &n)?;
            Ok(n)
        })
    }
}

impl EventLog for FileStore {
    fn append(&self, at: &TaskRef, e: &DomainEvent) -> PortResult<()> {
        append_json(&self.task_dir(at)?.join("events.jsonl"), e)
    }
    fn read(&self, at: &TaskRef) -> PortResult<Vec<DomainEvent>> {
        match self.home.find_task_dir(at) {
            Some(d) => read_jsonl(&d.join("events.jsonl")),
            None => Ok(vec![]),
        }
    }
    fn push_inbox(&self, at: &TaskRef, m: &InboxMessage) -> PortResult<()> {
        let dir = self.task_dir(at)?;
        locked(&dir, || append_json(&dir.join("inbox.jsonl"), m))
    }
    fn take_inbox(&self, at: &TaskRef) -> PortResult<Vec<InboxMessage>> {
        let dir = self.task_dir(at)?;
        locked(&dir, || {
            let path = dir.join("inbox.jsonl");
            let msgs = read_jsonl(&path)?;
            if path.exists() {
                write_atomic(&path, b"").map_err(io_err)?;
            }
            Ok(msgs)
        })
    }
}

impl ReportStore for FileStore {
    fn publish(&self, at: &TaskRef, meta: &ReportMeta, md: &str) -> PortResult<()> {
        let rdir = self.task_dir(at)?.join("reports");
        locked(&rdir, || {
            let index_path = rdir.join("index.json");
            let mut index: Vec<ReportMeta> = read_json(&index_path)?.unwrap_or_default();
            if index.iter().any(|m| m.id() == meta.id()) {
                return Err(PortError::AlreadyExists(meta.id().to_string()));
            }
            write_atomic(&rdir.join(format!("{}.md", meta.id())), md.as_bytes()).map_err(io_err)?;
            index.push(meta.clone());
            write_json_p(&index_path, &index)
        })
    }
    fn list(&self, at: &TaskRef) -> PortResult<Vec<ReportMeta>> {
        match self.home.find_task_dir(at) {
            Some(d) => Ok(read_json(&d.join("reports/index.json"))?.unwrap_or_default()),
            None => Ok(vec![]),
        }
    }
    fn get(&self, at: &TaskRef, id: &ReportId) -> PortResult<Option<(ReportMeta, String)>> {
        let Some(meta) = ReportStore::list(self, at)?.into_iter().find(|m| m.id() == id) else { return Ok(None) };
        let d = self.task_dir(at)?;
        let body = fs::read_to_string(d.join("reports").join(format!("{id}.md"))).map_err(io_err)?;
        Ok(Some((meta, body)))
    }
    fn save_draft(&self, at: &TaskRef, id: &str, md: &str) -> PortResult<()> {
        write_atomic(&self.task_dir(at)?.join("drafts").join(format!("{}.md", safe_name(id))), md.as_bytes()).map_err(io_err)
    }
    fn get_draft(&self, at: &TaskRef, id: &str) -> PortResult<Option<String>> {
        let Some(d) = self.home.find_task_dir(at) else { return Ok(None) };
        match fs::read_to_string(d.join("drafts").join(format!("{}.md", safe_name(id)))) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err(e)),
        }
    }
}

impl QuestionRepo for FileStore {
    fn create(&self, at: &TaskRef, q: &Question) -> PortResult<()> {
        let dir = self.task_dir(at)?;
        write_json_p(&dir.join("questions").join(format!("{}.json", q.id())), q)
    }
    fn get(&self, at: &TaskRef, id: &QuestionId) -> PortResult<Option<Question>> {
        match self.home.find_task_dir(at) {
            Some(d) => read_json(&d.join("questions").join(format!("{id}.json"))),
            None => Ok(None),
        }
    }
    fn list(&self, at: &TaskRef) -> PortResult<Vec<Question>> {
        let Some(d) = self.home.find_task_dir(at) else { return Ok(vec![]) };
        let mut out = vec![];
        for p in list_files(&d.join("questions"), "json").map_err(io_err)? {
            if let Some(q) = read_json::<Question>(&p)? {
                out.push(q);
            }
        }
        out.sort_by_key(|q| q.created_at());
        Ok(out)
    }
    fn update(&self, at: &TaskRef, id: &QuestionId, f: Mutation<Question>) -> PortResult<Question> {
        let dir = self.task_dir(at)?;
        let path = dir.join("questions").join(format!("{id}.json"));
        locked(&dir, || {
            let mut q: Question = read_json(&path)?.ok_or_else(|| PortError::NotFound(format!("question {id}")))?;
            f(&mut q)?;
            write_json_p(&path, &q)?;
            Ok(q)
        })
    }
}

impl ChannelRepo for FileStore {
    fn create(&self, at: &TaskRef, c: &Channel, secret: &str) -> PortResult<()> {
        let dir = self.task_dir(at)?;
        let stored = c.clone().with_secret_hash(sha256_hex(secret));
        write_json_p(&dir.join("channels").join(format!("{}.json", c.id())), &stored)
    }
    fn authenticate(&self, at: &TaskRef, id: &ChannelId, secret: &str) -> PortResult<Option<Channel>> {
        let Some(d) = self.home.find_task_dir(at) else { return Ok(None) };
        let Some(c) = read_json::<Channel>(&d.join("channels").join(format!("{id}.json")))? else { return Ok(None) };
        Ok((!c.is_revoked() && c.secret_sha256() == sha256_hex(secret)).then_some(c))
    }
    fn revoke(&self, at: &TaskRef, id: &ChannelId) -> PortResult<()> {
        let dir = self.task_dir(at)?;
        let path = dir.join("channels").join(format!("{id}.json"));
        locked(&dir, || {
            let mut c: Channel = read_json(&path)?.ok_or_else(|| PortError::NotFound(format!("channel {id}")))?;
            c.revoke();
            write_json_p(&path, &c)
        })
    }
}

impl RequestReceipts for FileStore {
    fn get(&self, at: &TaskRef, actor: &str, key: &str) -> PortResult<Option<Value>> {
        match self.home.find_task_dir(at) {
            Some(d) => read_json(&d.join("requests").join(safe_name(actor)).join(format!("{}.json", safe_name(key)))),
            None => Ok(None),
        }
    }
    fn put(&self, at: &TaskRef, actor: &str, key: &str, receipt: &Value) -> PortResult<bool> {
        let dir = self.task_dir(at)?;
        let path = dir.join("requests").join(safe_name(actor)).join(format!("{}.json", safe_name(key)));
        locked(&dir, || {
            if path.exists() {
                return Ok(false);
            }
            write_json_p(&path, receipt)?;
            Ok(true)
        })
    }
}

impl TranscriptLog for FileStore {
    fn append(&self, at: &TaskRef, sid: &str, entry: &Value) -> PortResult<()> {
        append_json(&self.task_dir(at)?.join("sessions").join(format!("{}.jsonl", safe_name(sid))), entry)
    }
    fn read(&self, at: &TaskRef, sid: &str) -> PortResult<Vec<Value>> {
        match self.home.find_task_dir(at) {
            Some(d) => read_jsonl(&d.join("sessions").join(format!("{}.jsonl", safe_name(sid)))),
            None => Ok(vec![]),
        }
    }
}

impl SettingsRepo for FileStore {
    fn routing(&self) -> PortResult<Routing> {
        self.load_cfg("routing.json", serde_json::json!({}))
    }
    fn save_routing(&self, r: &Routing) -> PortResult<()> {
        write_json_p(&self.cfg("routing.json"), r)
    }
    fn defaults(&self) -> PortResult<Defaults> {
        self.load_cfg("defaults.json", serde_json::json!({}))
    }
    fn save_defaults(&self, d: &Defaults) -> PortResult<()> {
        write_json_p(&self.cfg("defaults.json"), d)
    }
    fn connections(&self) -> PortResult<Connections> {
        self.load_cfg("connections.json", serde_json::json!({}))
    }
    fn save_connections(&self, c: &Connections) -> PortResult<()> {
        write_json_p(&self.cfg("connections.json"), c)
    }
    fn profiles(&self) -> PortResult<RoutingProfiles> {
        self.load_cfg("routing-profiles.json", serde_json::json!({}))
    }
    fn save_profiles(&self, p: &RoutingProfiles) -> PortResult<()> {
        write_json_p(&self.cfg("routing-profiles.json"), p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex_domain::testing::contract;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, FileStore) {
        let d = tempfile::tempdir().unwrap();
        let s = FileStore::new(Home::new(d.path()));
        (d, s)
    }

    #[test]
    fn file_store_satisfies_the_shared_contract() {
        // keep every tempdir alive for the whole run
        let dirs = std::cell::RefCell::new(vec![]);
        contract::run_all(|| {
            let (d, s) = store();
            dirs.borrow_mut().push(d);
            s
        });
    }

    #[test]
    fn on_disk_layout_matches_the_architecture() {
        let (d, s) = store();
        let (p, at) = contract::seed(&s);
        let nodes = nodes_from_plan(&contract::plan()).unwrap();
        NodeRepo::put(&s, &at, &nodes[0]).unwrap();
        EventLog::append(&s, &at, &DomainEvent::note("x")).unwrap();
        let (m, _) = ReportMeta::publish(None, "T", "s").unwrap();
        ReportStore::publish(&s, &at, &m, "# t").unwrap();
        ReportStore::save_draft(&s, &at, "d1", "x").unwrap();
        let (q, _) = Question::ask(QuestionSource::Coordinator, "q?", vec![], None).unwrap();
        QuestionRepo::create(&s, &at, &q).unwrap();
        let ch = Channel::coordinator();
        ChannelRepo::create(&s, &at, &ch, "sec").unwrap();
        RequestReceipts::put(&s, &at, "coordinator", "k", &json!(1)).unwrap();
        TranscriptLog::append(&s, &at, "s1", &json!(1)).unwrap();

        let pdir = s.home().find_project_dir(p.id()).unwrap();
        assert!(pdir.file_name().unwrap().to_string_lossy().starts_with("demo-app-"));
        assert!(pdir.join("project.json").is_file());
        let t = pdir.join("tasks").join(at.task.as_str());
        for rel in [
            "task.json".to_string(),
            "nodes/n_a.json".into(),
            "events.jsonl".into(),
            format!("reports/{}.md", m.id()),
            "reports/index.json".into(),
            "drafts/d1.md".into(),
            format!("questions/{}.json", q.id()),
            format!("channels/{}.json", ch.id()),
            "requests/coordinator/k.json".into(),
            "sessions/s1.jsonl".into(),
        ] {
            assert!(t.join(&rel).exists(), "missing {rel}");
        }
        drop(d);
    }

    #[test]
    fn channel_file_stores_only_the_secret_hash() {
        let (_d, s) = store();
        let (_, at) = contract::seed(&s);
        let ch = Channel::coordinator();
        ChannelRepo::create(&s, &at, &ch, "topsecret").unwrap();
        let raw = fs::read_to_string(s.home().find_task_dir(&at).unwrap().join("channels").join(format!("{}.json", ch.id()))).unwrap();
        assert!(!raw.contains("topsecret"));
        assert!(raw.contains(&sha256_hex("topsecret")));
    }

    #[test]
    fn concurrent_updates_do_not_lose_writes() {
        let (_d, s) = store();
        let (_, at) = contract::seed(&s);
        let s = std::sync::Arc::new(s);
        let hs: Vec<_> = (0..6)
            .map(|_| {
                let (s, at) = (s.clone(), at.clone());
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        TaskRepo::update(&*s, &at, &mut |t| {
                            // a deterministic state walk: any lost update changes the final replan count
                            match t.state() {
                                TaskState::Draft => t.start_planning()?,
                                TaskState::Planning => t.accept_plan(contract::plan())?,
                                _ => t.request_replan()?,
                            };
                            Ok(())
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        hs.into_iter().for_each(|h| h.join().unwrap());
        // calls 1,2 = plan; then every second call replans: calls 3,5,..,59
        assert_eq!(TaskRepo::get(&*s, &at).unwrap().unwrap().replans(), 29);
    }

    #[test]
    fn torn_last_event_line_is_ignored_but_midfile_corruption_is_reported() {
        let (_d, s) = store();
        let (_, at) = contract::seed(&s);
        EventLog::append(&s, &at, &DomainEvent::note("ok")).unwrap();
        let path = s.home().find_task_dir(&at).unwrap().join("events.jsonl");
        append_line(&path, "{\"type\":\"no").unwrap();
        assert_eq!(EventLog::read(&s, &at).unwrap().len(), 1);
        EventLog::append(&s, &at, &DomainEvent::note("later")).unwrap();
        assert!(matches!(EventLog::read(&s, &at), Err(PortError::Corrupt(_))));
    }

    #[test]
    fn corrupt_task_json_is_reported_not_swallowed() {
        let (_d, s) = store();
        let (_, at) = contract::seed(&s);
        fs::write(s.home().find_task_dir(&at).unwrap().join("task.json"), "{nope").unwrap();
        assert!(matches!(TaskRepo::get(&s, &at), Err(PortError::Corrupt(_))));
    }

    // ---- settings / legacy import -------------------------------------------------------------

    fn legacy_dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for f in LEGACY_FILES {
            fs::write(d.path().join(f), json!({"file": f}).to_string()).unwrap();
        }
        fs::create_dir_all(d.path().join("secrets")).unwrap();
        fs::write(d.path().join("secrets/key"), "x").unwrap();
        fs::write(d.path().join("routing.json.cortex-backup-1"), "bak").unwrap();
        fs::write(d.path().join("connections.lock"), "").unwrap();
        d
    }

    #[test]
    fn import_copies_only_whitelisted_files_and_never_overwrites() {
        let (_d, s) = store();
        let src = legacy_dir();
        let copied = s.import_from_legacy(src.path()).unwrap();
        assert_eq!(copied.len(), 7);
        let cfg = s.home().config_dir();
        let mut names: Vec<_> = fs::read_dir(&cfg).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        names.sort();
        let mut expect: Vec<_> = LEGACY_FILES.iter().map(|s| s.to_string()).collect();
        expect.sort();
        assert_eq!(names, expect, "no secrets, backups or locks");
        // local edits survive a second import
        fs::write(cfg.join("routing.json"), "{\"mine\":1}").unwrap();
        assert!(s.import_from_legacy(src.path()).unwrap().is_empty());
        assert_eq!(fs::read_to_string(cfg.join("routing.json")).unwrap(), "{\"mine\":1}");
        // missing source dir is not an error
        assert!(s.import_from_legacy(Path::new("/nonexistent-cortex")).unwrap().is_empty());
    }

    #[test]
    fn missing_settings_files_load_as_empty() {
        let (_d, s) = store();
        assert_eq!(s.routing().unwrap(), Routing::default());
        assert_eq!(s.connections().unwrap(), Connections::default());
        assert!(s.profiles().unwrap().profiles.is_empty());
    }

    /// Uses a COPY of the user's real settings when present; skipped otherwise.
    #[test]
    fn real_user_settings_round_trip_losslessly_and_activation_works() {
        let Some(real) = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/cortex")).filter(|p| p.join("routing-profiles.json").is_file()) else {
            eprintln!("skipped: no ~/.config/cortex");
            return;
        };
        let (_d, s) = store();
        s.import_from_legacy(&real).unwrap();
        let cfg = s.home().config_dir();
        let sem = |n: &str| serde_json::from_str::<Value>(&fs::read_to_string(cfg.join(n)).unwrap()).unwrap();

        let (before_profiles, before_routing, before_defaults, before_conn) =
            (sem("routing-profiles.json"), sem("routing.json"), sem("defaults.json"), sem("connections.json"));
        let original_profiles_bytes = fs::read(cfg.join("routing-profiles.json")).unwrap();

        let profiles = s.profiles().unwrap();
        s.save_profiles(&profiles).unwrap();
        s.save_routing(&s.routing().unwrap()).unwrap();
        s.save_defaults(&s.defaults().unwrap()).unwrap();
        s.save_connections(&s.connections().unwrap()).unwrap();

        assert_eq!(sem("routing-profiles.json"), before_profiles);
        assert_eq!(sem("routing.json"), before_routing);
        assert_eq!(sem("defaults.json"), before_defaults);
        assert_eq!(sem("connections.json"), before_conn);
        // informational: byte identity (the originals are pretty JSON, so usually identical)
        eprintln!("routing-profiles.json byte-identical: {}", fs::read(cfg.join("routing-profiles.json")).unwrap() == original_profiles_bytes);

        // every preset can be activated and yields exactly its routing section
        for name in profiles.profiles.keys().cloned().collect::<Vec<_>>() {
            s.activate_profile(&name).unwrap();
            let preset_routing = profiles.preset(&name).unwrap().routing().unwrap().unwrap();
            assert_eq!(s.routing().unwrap(), preset_routing, "{name}");
            assert_eq!(s.profiles().unwrap().active.as_deref(), Some(name.as_str()));
        }
    }
}
