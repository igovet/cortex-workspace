//! Owner-run purge of runtime tasks that no Workspace task is bound to (tasks created by
//! earlier hosts, or never bound), with every dependent row, in bounded batches under the
//! store's exclusive access lock. A Workspace-bound task is never selected. Git worktrees are
//! never touched: a task that still has a checkout or unintegrated work is reported and kept.
use super::*;
use std::time::Duration;

/// Tasks deleted per exclusive-lock acquisition.
pub const UNBOUND_BATCH: usize = 8;

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnboundReport {
    /// Unbound tasks that are old and quiet enough to delete (dry run) or were deleted.
    pub candidates: usize,
    pub deleted: usize,
    /// Candidates by runtime state.
    pub by_state: std::collections::BTreeMap<String, usize>,
    /// Kept tasks as (task id, refusal code); never silently dropped.
    pub retained: Vec<(String, String)>,
    pub bound_untouched: usize,
    /// More deletable tasks remain than one batch handled.
    pub more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_error: Option<String>,
}

fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|b| b.trim().to_owned())
        .unwrap_or_default()
}

/// Why `task` must be kept, if it must. Terminal state is not required (leftover
/// non-terminal tasks of departed hosts are the point), but a live process, a recent
/// change, a retained checkout or unintegrated work all protect it.
fn protected(db: &Connection, task: &str, newer_than: &str) -> CoreResult<Option<String>> {
    let recent: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks t LEFT JOIN runtime_tasks r ON r.task_id=t.id
         WHERE t.id=?1 AND (t.created_at>=?2 OR coalesce(r.updated_at,'')>=?2))",
        (task, newer_than),
        |r| r.get(0),
    )?;
    if recent {
        return Ok(Some("recently_active".into()));
    }
    let boot = boot_id();
    let live: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM attempt_process_registry WHERE task_id=?1 AND terminated_at IS NULL
         AND (?2='' OR boot_id=?2))",
        (task, &boot),
        |r| r.get(0),
    )?;
    if live {
        return Ok(Some("live_process".into()));
    }
    if crate::workspace::worktrees::installed(db)?
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM native_worktree_starts WHERE runtime_task_id=?)",
            [task],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(Some("worktree_retained".into()));
    }
    for check in [
        crate::workspace::worktrees::assignments::require_integrated(db, task),
        crate::workspace::worktrees::assignments::disposition::require_purge_safe(db, task),
    ] {
        match check {
            Err(CoreError::Refused(code)) => return Ok(Some(code.into())),
            other => other?,
        }
    }
    Ok(None)
}

impl Store {
    /// Read-only count of what a purge would do: needs no exclusive lock and works on a
    /// live read-only open, so it is safe while the service runs.
    pub fn count_unbound_tasks(&self, idle: Duration) -> CoreResult<UnboundReport> {
        self.read(|db| Ok(self.select_unbound(db, idle)?.0))
    }

    fn select_unbound(
        &self,
        db: &Connection,
        idle: Duration,
    ) -> CoreResult<(UnboundReport, Vec<String>, String)> {
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?
            .to_owned();
        let newer_than = (chrono::Utc::now()
            - chrono::Duration::from_std(idle).unwrap_or_default())
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, false);
        let mut report = UnboundReport::default();
        let bound_clause =
            "NOT EXISTS(SELECT 1 FROM workspace_executions e WHERE e.runtime_task_id=t.id)";
        let has_exec = schema::tables(db)?.contains("workspace_executions");
        let sql = format!(
            "SELECT t.id, coalesce(r.state,'UNKNOWN') FROM tasks t LEFT JOIN runtime_tasks r ON r.task_id=t.id
             WHERE t.project_root=?1 AND {} ORDER BY t.created_at, t.id",
            if has_exec { bound_clause } else { "1" }
        );
        let tasks: Vec<(String, String)> = db
            .prepare(&sql)?
            .query_map([&root], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        if has_exec {
            report.bound_untouched = db.query_row(
                "SELECT count(*) FROM tasks t WHERE t.project_root=?1 AND EXISTS(SELECT 1 FROM workspace_executions e WHERE e.runtime_task_id=t.id)",
                [&root],
                |r| r.get::<_, i64>(0),
            )? as usize;
        }
        let mut deletable = Vec::new();
        for (task, state) in tasks {
            safe_id(&task)?;
            match protected(db, &task, &newer_than)? {
                Some(code) => report.retained.push((task, code)),
                None => {
                    *report.by_state.entry(state).or_default() += 1;
                    report.candidates += 1;
                    deletable.push(task);
                }
            }
        }
        Ok((report, deletable, newer_than))
    }

    /// Delete up to `limit` unbound tasks of this project that were last active before
    /// `idle` ago. `dry_run` only counts. The caller repeats while `more` is set. Taking the
    /// exclusive access lock fails `busy` while the service (or any other holder) has the
    /// store open; the caller reports that as the service running.
    pub fn purge_unbound_tasks(
        &self,
        dry_run: bool,
        limit: usize,
        idle: Duration,
    ) -> CoreResult<UnboundReport> {
        if dry_run {
            return self.count_unbound_tasks(idle);
        }
        if matches!(
            self.mode,
            OpenMode::LiveReadOnly | OpenMode::InspectImmutable
        ) {
            return refuse("inspection_read_only");
        }
        let _access = AccessLock::acquire(
            &self.key.directory().join(".access.lock"),
            false,
            true,
            Duration::ZERO,
        )?;
        // Every writable connection (the running service's included) holds the shared
        // connections lock; deleting needs this to be the only one.
        self._connection_guard
            .as_ref()
            .ok_or(CoreError::Refused("inspection_read_only"))?
            .upgrade()?;
        self.key.validate_sidecars()?;
        let metadata = self.key.database().symlink_metadata()?;
        if (metadata.dev(), metadata.ino()) != self.identity {
            return refuse("storage_replaced");
        }
        let mut db = self
            .connection
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let _file = self.file_write_guard(&mut db, false)?;
        let (mut report, deletable, newer_than) = self.select_unbound(&db, idle)?;
        report.more = deletable.len() > limit;
        for runtime in deletable.into_iter().take(limit) {
            // Re-check inside the fence right before the deletion transaction.
            if let Some(code) = protected(&db, &runtime, &newer_than)? {
                report.retained.push((runtime, code));
                continue;
            }
            // Files first (drafts, snapshots, candidate stages, the task directory), exactly as
            // the archived-task purge does; the intent is the unbound state itself.
            remove_task_files(self, &db, &runtime)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let still_unbound: bool = tx
                .query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM workspace_executions WHERE runtime_task_id=?)",
                    [&runtime],
                    |r| r.get(0),
                )
                .or_else(|_| Ok::<_, rusqlite::Error>(true))?;
            if !still_unbound {
                continue;
            }
            let tables = purge_relations(self, &tx)?;
            let jsonl_paths = task_jsonl_paths(self, &tx, &tables, &runtime)?;
            // The append-only history tables refuse a delete unless the task is marked for deletion,
            // exactly as the archived-task purge marks it; DELETIONS removes the mark last.
            if tables.contains("pending_deletions") {
                tx.execute(
                    "INSERT OR IGNORE INTO pending_deletions VALUES (?)",
                    [&runtime],
                )?;
            }
            super::super::owner_commands::purge_task(self, None, Some(&runtime))?;
            for sql in DELETIONS {
                let table = sql.split_whitespace().nth(2).unwrap();
                if !tables.contains(table) {
                    continue;
                }
                if table == "deliveries" {
                    tx.execute(sql, (&runtime, "create_task", "$.task_id", &runtime))?;
                } else {
                    tx.execute(sql, [&runtime])?;
                }
            }
            let cleanup = self.commit_purge(tx, &jsonl_paths)?;
            report.deleted += 1;
            if let Some(error) = cleanup {
                report.cleanup_error = Some(error.code().to_owned());
                report.more = report.deleted < report.candidates;
                break;
            }
        }
        if report.deleted > 0 {
            self.key.notify_committed();
        }
        Ok(report)
    }

    /// One-time space reclamation after a purge: moves the file to incremental auto-vacuum and
    /// rewrites it, so later deletions return pages in bounded steps. Needs free disk space of the
    /// database size; it refuses (and changes nothing) when there is not enough.
    pub fn reclaim_space(&self) -> CoreResult<(u64, u64)> {
        self._connection_guard
            .as_ref()
            .ok_or(CoreError::Refused("inspection_read_only"))?
            .upgrade()?;
        let _access = AccessLock::acquire(
            &self.key.directory().join(".access.lock"),
            false,
            true,
            Duration::ZERO,
        )?;
        // File-backed deletion checkpoints its state as part of the commit.
        if self.file_state.is_some() {
            return Ok((0, 0));
        }
        let db = self
            .connection
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let _: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        let before = self.key.database().metadata()?.len();
        let free_pages: u64 =
            db.query_row("PRAGMA freelist_count", [], |r| r.get::<_, i64>(0))? as u64;
        let incremental = db.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))? == 2;
        if incremental && free_pages == 0 {
            return Ok((before, before));
        }
        if available_bytes(&self.key.directory()) < before.saturating_add(before / 8) {
            return refuse("insufficient_space");
        }
        db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM")?;
        let _: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        Ok((before, self.key.database().metadata()?.len()))
    }
}

fn available_bytes(dir: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return 0;
    };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return 0;
    }
    (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64)
}

/// The file removals of a task purge: draft sources, workspace snapshots, candidate stages and
/// the task's private directory. Identical safety to the archived-task purge.
fn remove_task_files(store: &Store, db: &Connection, runtime: &str) -> CoreResult<()> {
    let sources = db
        .prepare("SELECT path,device,inode,published_digest,id,kind FROM drafts WHERE task_id=?")?
        .query_map([runtime], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (path, _, _, _, id, kind) in &sources {
        safe_id(id)?;
        let leaf = if kind == "pipeline" {
            "pipeline-drafts"
        } else {
            "draft-reports"
        };
        if Path::new(path) != store.key.directory().join(leaf).join(format!("{id}.md")) {
            return refuse("unsafe_storage");
        }
    }
    for (path, device, inode, sha, _, _) in sources {
        remove_source(
            &store.key.directory(),
            Path::new(&path),
            device,
            inode,
            sha.as_deref(),
        )?;
    }
    let snapshots = db
        .prepare("SELECT root_path,base_path FROM workspace_snapshots WHERE task_id=? AND cleaned_up_at IS NULL")?
        .query_map([runtime], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    for (a, b) in snapshots {
        for path in [a, b].into_iter().flatten() {
            remove_tree(store, Path::new(&path), "workspaces")?;
        }
    }
    let stages = if schema::tables(db)?.contains("candidate_staging") {
        db.prepare("SELECT stage_path FROM candidate_staging WHERE task_id=?")?
            .query_map([runtime], |r| r.get::<_, Option<String>>(0))?
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    for path in stages.into_iter().flatten() {
        let parent = Path::new(&path)
            .parent()
            .ok_or(CoreError::Refused("unsafe_storage"))?;
        remove_tree(store, parent, "candidates")?;
    }
    remove_task_directory(store, runtime)
}
