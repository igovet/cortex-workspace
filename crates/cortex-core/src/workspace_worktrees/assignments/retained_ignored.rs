//! Evidence for keeping package material outside a required scoped transfer.
use super::{ordinary, policy, CoreResult, OrdinaryBaseline, Worktree};
use crate::store::owner_file_leases::RelativePath;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;

pub(super) const POLICY_VERSION: u32 = 3;

#[derive(Debug)]
pub(super) struct Unclassified {
    pub(super) path: String,
    pub(super) reason: &'static str,
    pub(super) keep_both: Option<Pair>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Pair {
    target_root_sha256: String,
    source: (u32, String),
    target: (u32, String),
}

impl Pair {
    fn observe(source: &Path, target: &Path, path: &str) -> CoreResult<Option<Self>> {
        let Some(from) = ordinary::ignored_version(source, path)? else {
            return Ok(None);
        };
        let Some(to) = ordinary::ignored_version(target, path)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            target_root_sha256: crate::digest(target.as_os_str().as_encoded_bytes()),
            source: from,
            target: to,
        }))
    }
}

fn approved_pair(
    db: &Connection,
    task: &str,
    assignment: &str,
    checkout: &str,
    path: &str,
    pair: &Pair,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events answer
         JOIN runtime_tasks t ON t.task_id=answer.task_id
         JOIN runtime_events proof ON proof.id=json_extract(answer.payload_json,'$.blocker_event')
           AND proof.task_id=answer.task_id AND proof.id<answer.id
           AND proof.actor='runtime' AND proof.type='ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_BLOCKED'
           AND json_extract(proof.payload_json,'$.assignment_ref')=?2
           AND json_extract(proof.payload_json,'$.path')=?4
           AND json_extract(proof.payload_json,'$.keep_both.target_root_sha256')=
               json_extract(?5,'$.target_root_sha256')
           AND json_extract(proof.payload_json,'$.keep_both.source')=json_extract(?5,'$.source')
           AND json_extract(proof.payload_json,'$.keep_both.target')=json_extract(?5,'$.target')
         WHERE answer.task_id=?1 AND answer.actor='runtime'
           AND ((answer.type='ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH' AND EXISTS(
                 SELECT 1 FROM pending_questions q WHERE q.task_id=answer.task_id AND q.status='answered'
                   AND q.id=json_extract(answer.payload_json,'$.question_id') AND q.assignment_ref=?2))
             OR (answer.type='ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH_AUTO' AND EXISTS(
                 SELECT 1 FROM runtime_events consultation WHERE consultation.task_id=answer.task_id
                   AND consultation.actor='runtime' AND consultation.type='ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED'
                   AND consultation.id=json_extract(answer.payload_json,'$.consultation_event')
                   AND consultation.id>proof.id AND consultation.id<answer.id
                   AND json_extract(consultation.payload_json,'$.outcome')='keep_both'
                   AND json_extract(consultation.payload_json,'$.blocker_event')=proof.id
                   AND json_extract(consultation.payload_json,'$.assignment_ref')=?2
                   AND json_extract(consultation.payload_json,'$.checkout_id')=?3
                   AND json_extract(consultation.payload_json,'$.current_revision')=t.revision
                   AND json_extract(consultation.payload_json,'$.current_plan_event')=
                       json_extract(answer.payload_json,'$.current_plan_event'))))
           AND json_extract(answer.payload_json,'$.assignment_ref')=?2
           AND json_extract(answer.payload_json,'$.checkout_id')=?3
           AND json_extract(answer.payload_json,'$.current_revision')=t.revision
           AND json_extract(answer.payload_json,'$.current_plan_event')=(
             SELECT coalesce(max(p.id),0) FROM runtime_events p WHERE p.task_id=t.task_id
               AND p.actor='runtime' AND p.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
               AND json_extract(p.payload_json,'$.revision')=t.revision))",
        (
            task,
            assignment,
            checkout,
            path,
            serde_json::to_string(pair)?,
        ),
        |row| row.get(0),
    )?)
}

/// A declared output the runtime copies into the destination itself: the source
/// version and the destination version it replaces (none when the path is absent).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct OutputCopy {
    pub(super) source: (u32, String),
    pub(super) replaces: Option<(u32, String)>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct Custody {
    pub(super) path: std::path::PathBuf,
    pub(super) directories: BTreeSet<String>,
    pub(super) directories_truncated: bool,
    pub(super) entries: usize,
    pub(super) inventory_sha256: String,
    pub(super) keep_both: BTreeMap<String, Pair>,
    pub(super) copies: BTreeMap<String, OutputCopy>,
}

impl Custody {
    /// The kept pairs and the planned copies still match the observed files. A copy
    /// already applied (the destination equals the source) still matches.
    pub(super) fn recheck(&self, source: &Path, target: &Path) -> CoreResult<bool> {
        if !recheck_pairs(&self.keep_both, source, target)? {
            return Ok(false);
        }
        for (path, copy) in &self.copies {
            if ordinary::ignored_version(source, path)?.as_ref() != Some(&copy.source) {
                return Ok(false);
            }
            let current = ordinary::ignored_version(target, path)?;
            if current != copy.replaces && current.as_ref() != Some(&copy.source) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Copy every planned declared output and return the applied copies.
    pub(super) fn copy_outputs(&self, source: &Path, target: &Path) -> CoreResult<bool> {
        for (path, copy) in &self.copies {
            if ordinary::ignored_version(target, path)?.as_ref() == Some(&copy.source) {
                continue;
            }
            if ordinary::copy_ignored(source, target, path)?.as_ref() != Some(&copy.source)
                || ordinary::ignored_version(target, path)?.as_ref() != Some(&copy.source)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

enum DeclaredOutput {
    /// The destination already holds the same file.
    Present,
    Copy(OutputCopy),
    KeepBoth(Pair),
    /// Not a regular file on one side, or a link on the destination path.
    Unsupported,
}

/// Classify an ignored file the task declared as its output. It is copied when the
/// destination has no such file or holds a version the runtime wrote there itself
/// (an earlier copy, or a copy of an interrupted transfer); a different version the
/// runtime cannot account for is kept apart in the copy.
fn declared_output(
    db: &Connection,
    source: &Path,
    target: &Path,
    source_fd: &File,
    target_fd: &File,
    path: &str,
) -> CoreResult<DeclaredOutput> {
    if ordinary::ignored_link(source_fd, path)?.is_some()
        || ordinary::ignored_link(target_fd, path)?.is_some()
    {
        return Ok(DeclaredOutput::Unsupported);
    }
    let Some(from) = ordinary::ignored_version(source, path)? else {
        return Ok(DeclaredOutput::Unsupported);
    };
    if ordinary::identical_ignored(source, target, source_fd, target_fd, path)? {
        return Ok(DeclaredOutput::Present);
    }
    let current = match ordinary::ignored_version(target, path) {
        Ok(current) => current,
        Err(_) => return Ok(DeclaredOutput::Unsupported),
    };
    let Some(current) = current else {
        return Ok(DeclaredOutput::Copy(OutputCopy {
            source: from,
            replaces: None,
        }));
    };
    let root = crate::digest(target.as_os_str().as_encoded_bytes());
    let fingerprint = serde_json::to_string(&current)?;
    let runtime_written: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE actor='runtime'
           AND type='ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_COPIED'
           AND json_extract(payload_json,'$.target_root_sha256')=?1
           AND json_extract(payload_json,'$.path')=?2
           AND json_extract(payload_json,'$.fingerprint')=json(?3))
         OR EXISTS(SELECT 1 FROM runtime_events i WHERE i.actor='runtime'
           AND i.type='ASSIGNMENT_WORKTREE_INTEGRATING'
           AND json_extract(i.payload_json,'$.ignored_copies_root')=?1
           AND json_type(i.payload_json,'$.ignored_copies.' || json_quote(?2)) IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM runtime_events done WHERE done.task_id=i.task_id
             AND done.actor='runtime' AND done.id>i.id
             AND done.type IN ('ASSIGNMENT_WORKTREE_INTEGRATED','ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_COPIED')
             AND json_extract(done.payload_json,'$.checkout_id')=json_extract(i.payload_json,'$.checkout_id')))",
        (&root, path, &fingerprint),
        |row| row.get(0),
    )?;
    if runtime_written {
        return Ok(DeclaredOutput::Copy(OutputCopy {
            source: from,
            replaces: Some(current),
        }));
    }
    Ok(match Pair::observe(source, target, path)? {
        Some(pair) => DeclaredOutput::KeepBoth(pair),
        None => DeclaredOutput::Unsupported,
    })
}

pub(super) fn recheck_pairs(
    pairs: &BTreeMap<String, Pair>,
    source: &Path,
    target: &Path,
) -> CoreResult<bool> {
    for (path, pair) in pairs {
        if Pair::observe(source, target, path)?.as_ref() != Some(pair) {
            return Ok(false);
        }
    }
    Ok(true)
}

struct Declared {
    scopes: Vec<String>,
    references: Vec<String>,
}

impl Declared {
    fn read(db: &Connection, task: &str, assignment: &str, scope: &[String]) -> CoreResult<Self> {
        let mut stmt = db.prepare(
            "SELECT n.revision,n.node_id,n.role,n.stage,n.assignment_ref,
                    n.scope_json,n.objective,coalesce(n.result_json,'')
             FROM runtime_nodes n
             JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
             WHERE n.task_id=? AND n.stage='execution'",
        )?;
        let mut scopes = scope.to_vec();
        let mut references = Vec::new();
        let mut rows = stmt.query([task])?;
        while let Some(row) = rows.next()? {
            let node: String = row.get(1)?;
            let role: String = row.get(2)?;
            let stage: String = row.get(3)?;
            if !policy::node_read_only(db, task, row.get(0)?, &node, &role, &stage)? {
                let current: Option<String> = row.get(4)?;
                scopes.extend(policy::effective_scope_tx(
                    db,
                    task,
                    current.as_deref(),
                    &row.get::<_, String>(5)?,
                )?);
            }
            references.push(row.get(6)?);
            references.push(row.get(7)?);
        }
        let older: Option<(String, String)> = db
            .query_row(
                "SELECT n.objective,coalesce(n.result_json,'')
             FROM assignment_worktrees w JOIN runtime_nodes n
               ON n.task_id=w.task_id AND n.node_id=w.node_id AND n.revision=w.revision
             WHERE w.task_id=? AND w.assignment_ref=?",
                (task, assignment),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((objective, result)) = older {
            references.extend([objective, result]);
        }
        let (goal, plan): (String, String) = db.query_row(
            "SELECT goal,coalesce(plan_json,'') FROM runtime_tasks WHERE task_id=?",
            [task],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        references.extend([goal, plan]);
        let mut statements = db.prepare(
            "SELECT a.artifacts FROM report_provenance a
             JOIN editions e ON e.sequence=a.edition_sequence
             JOIN reports r ON r.id=e.report_id
             WHERE r.task_id=? AND a.artifacts!='[]'",
        )?;
        for entry in statements.query_map([task], |row| row.get::<_, String>(0))? {
            references.push(entry?);
        }
        Ok(Self { scopes, references })
    }
}

#[path = "retained_reproducible.rs"]
mod reproducible;

/// The source remains in place and retains purge protection. An ignored entry
/// can stay there only outside the task's declared effects. An identical
/// target file covers its contents. Source-only reproduction is proved by
/// cache or installer metadata, with no transfer or credit for those entries.
pub(super) fn observe(
    db: &Connection,
    task: &str,
    assignment: &str,
    source: &Worktree,
    target: &Path,
    scope: &[String],
    baseline: &OrdinaryBaseline,
    delta: &ordinary::Baseline,
    unclassified: &mut Option<Unclassified>,
) -> CoreResult<Option<Custody>> {
    observe_inner(
        db,
        task,
        assignment,
        source,
        Some(target),
        scope,
        baseline,
        delta,
        unclassified,
        false,
    )
}

/// Only the ignored files the task declared as its outputs, for a transfer that does
/// not take custody of other ignored files. Anything else is left as before.
pub(super) fn observe_declared(
    db: &Connection,
    task: &str,
    assignment: &str,
    source: &Worktree,
    target: &Path,
    scope: &[String],
    baseline: &OrdinaryBaseline,
    delta: &ordinary::Baseline,
) -> CoreResult<Option<Custody>> {
    observe_inner(
        db,
        task,
        assignment,
        source,
        Some(target),
        scope,
        baseline,
        delta,
        &mut None,
        true,
    )
}

pub(super) fn observe_reproducible_only(
    db: &Connection,
    task: &str,
    assignment: &str,
    source: &Worktree,
    scope: &[String],
    baseline: &OrdinaryBaseline,
) -> CoreResult<Option<Custody>> {
    observe_inner(
        db,
        task,
        assignment,
        source,
        None,
        scope,
        baseline,
        &ordinary::Baseline::new(),
        &mut None,
        false,
    )
}

fn observe_inner(
    db: &Connection,
    task: &str,
    assignment: &str,
    source: &Worktree,
    target: Option<&Path>,
    scope: &[String],
    baseline: &OrdinaryBaseline,
    delta: &ordinary::Baseline,
    unclassified: &mut Option<Unclassified>,
    declared_only: bool,
) -> CoreResult<Option<Custody>> {
    let mut journal = match baseline {
        OrdinaryBaseline::Journal { .. } => Some(db.prepare(
            "SELECT fingerprint_json FROM assignment_worktree_baseline_files
             WHERE task_id=? AND checkout_id=? AND path=?",
        )?),
        OrdinaryBaseline::Legacy(_) => None,
    };
    let mut declared = None;
    let mut roots = None;
    let mut packages = BTreeMap::new();
    let mut reproducible = reproducible::Inventory::default();
    let mut directories = BTreeSet::new();
    let mut digest = Sha256::new();
    let mut entries = 0;
    let mut directories_truncated = false;
    let mut keep_both = BTreeMap::new();
    let mut copies = BTreeMap::new();
    ordinary::require_retained_ignored(&source.path, |path| {
        let mut block = |reason, keep_both| {
            *unclassified = Some(Unclassified {
                path: path.to_owned(),
                reason,
                keep_both,
            });
            Ok(false)
        };
        let already_observed = delta.contains_key(path)
            || match baseline {
                OrdinaryBaseline::Legacy(paths) => paths.get(path).is_some_and(Option::is_some),
                OrdinaryBaseline::Journal { .. } => {
                    let fingerprint: Option<String> = journal
                        .as_mut()
                        .expect("journal lookup")
                        .query_row((task, &source.id, path), |row| row.get(0))
                        .optional()?;
                    fingerprint
                        .as_deref()
                        .map(serde_json::from_str::<Option<(u32, String)>>)
                        .transpose()?
                        .flatten()
                        .is_some()
                }
            };
        if already_observed {
            return Ok(true);
        }
        if RelativePath::new(path).is_err() {
            if declared_only {
                return Ok(true);
            }
            return block("unsafe_ignored_path", None);
        }
        let package_location = path
            .split('/')
            .scan(0, |offset, name| {
                let previous = *offset;
                *offset += name.len() + 1;
                Some((previous, name))
            })
            .find_map(|(offset, name)| (name == "node_modules").then_some(offset));
        if declared.is_none() {
            declared = Some(Declared::read(db, task, assignment, scope)?);
        }
        let declared = declared.as_ref().expect("declarations loaded");
        if declared
            .scopes
            .iter()
            .any(|entry| !matches!(entry.as_str(), "." | "**") && policy::scope_covers(entry, path))
            || declared.references.iter().any(|entry| entry.contains(path))
        {
            if roots.is_none() {
                roots = Some((
                    File::open(&source.path)?,
                    target.map(File::open).transpose()?,
                ));
            }
            let (source_fd, target_fd) = roots.as_ref().expect("checkout descriptors opened");
            let (Some(target), Some(target_fd)) = (target, target_fd.as_ref()) else {
                return block("declared_output", None);
            };
            match declared_output(db, &source.path, target, source_fd, target_fd, path)? {
                DeclaredOutput::Present => {}
                DeclaredOutput::Copy(copy) => {
                    copies.insert(path.to_owned(), copy);
                }
                DeclaredOutput::KeepBoth(pair) => {
                    keep_both.insert(path.to_owned(), pair);
                }
                DeclaredOutput::Unsupported if declared_only => return Ok(true),
                DeclaredOutput::Unsupported => return block("declared_output", None),
            }
            let retained_at = Path::new(path)
                .parent()
                .and_then(Path::to_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(".")
                .to_owned();
            if directories.len() < 64 || directories.contains(&retained_at) {
                directories.insert(retained_at);
            } else {
                directories_truncated = true;
            }
            digest.update((path.len() as u64).to_le_bytes());
            digest.update(path.as_bytes());
            entries += 1;
            return Ok(true);
        }
        if declared_only {
            return Ok(true);
        }
        if roots.is_none() {
            roots = Some((
                File::open(&source.path)?,
                target.map(File::open).transpose()?,
            ));
        }
        let (source_fd, target_fd) = roots.as_ref().expect("checkout descriptors opened");
        let retained_at = if let Some(root) = reproducible.root(source_fd, source, path)? {
            root
        } else if let (Some(target), Some(target_fd)) = (target, target_fd.as_ref()) {
            if let Some(location) = package_location {
                let package = &path[..location + "node_modules".len()];
                if package.len() == path.len() {
                    return block("not_a_package_entry", None);
                }
                let package_verified = if let Some(known) = packages.get(package) {
                    *known
                } else {
                    let lock = format!("{}package-lock.json", &path[..location]);
                    let current = ordinary::version(&source.path, &lock)?;
                    let baseline = ordinary::original(
                        &source.path,
                        &source.base_sha,
                        &ordinary::Baseline::new(),
                        &lock,
                    )?;
                    let known = current.is_some()
                        && current == baseline
                        && current == ordinary::version(target, &lock)?;
                    packages.insert(package.to_owned(), known);
                    known
                };
                if !package_verified {
                    return block("package_lock_changed", None);
                }
                if ordinary::identical_ignored(&source.path, target, source_fd, target_fd, path)? {
                    package.to_owned()
                } else {
                    return block("nonmatching_dependency", None);
                }
            } else {
                if !ordinary::identical_ignored(&source.path, target, source_fd, target_fd, path)? {
                    let pair = Pair::observe(&source.path, target, path)?;
                    let Some(pair) = pair else {
                        return block("unclassified_ignored_output", None);
                    };
                    if !approved_pair(db, task, assignment, &source.id, path, &pair)? {
                        return block("unclassified_ignored_output", Some(pair));
                    }
                    keep_both.insert(path.to_owned(), pair);
                }
                Path::new(path)
                    .parent()
                    .and_then(Path::to_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(".")
                    .to_owned()
            }
        } else {
            return block("unclassified_ignored_output", None);
        };
        if directories.len() < 64 || directories.contains(&retained_at) {
            directories.insert(retained_at);
        } else {
            directories_truncated = true;
        }
        digest.update((path.len() as u64).to_le_bytes());
        digest.update(path.as_bytes());
        entries += 1;
        Ok(true)
    })?;
    if entries == 0 {
        return Ok(None);
    }
    Ok(Some(Custody {
        path: source.path.clone(),
        directories,
        directories_truncated,
        entries,
        inventory_sha256: format!("{:x}", digest.finalize()),
        keep_both,
        copies,
    }))
}
