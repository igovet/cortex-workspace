//! Deleting a Git worktree on the owner's say-so.
//!
//! Two different callers reach a worktree's removal. Automatic and background cleanup never
//! forces: a dirty or unmerged checkout stays. The owner's explicit dialog choice ("Delete and
//! discard N files, M commits") is the one request that may throw work away, so it alone carries
//! `discard: true`. Even then nothing is guessed: the main checkout, a checkout a task or another
//! process is still working in are refused with the reason, and the web UI does not offer the
//! button for them.
use super::*;

/// What the owner asked to delete, resolved against the store and Git.
struct Target {
    path: PathBuf,
    branch: String,
    /// The task draft that owns this checkout, when one does.
    draft: Option<String>,
    /// Git lists the entry but its folder is gone.
    missing: bool,
}

/// A process whose working directory is inside the checkout.
fn processes_in(path: &Path) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    let me = std::process::id();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(cwd) = fs::read_link(entry.path().join("cwd")) else {
            continue;
        };
        if cwd.starts_with(path) {
            let name = fs::read_to_string(entry.path().join("comm"))
                .map(|n| n.trim().to_owned())
                .unwrap_or_default();
            found.push((pid, name));
        }
    }
    found
}

impl Git {
    async fn delete_target(&mut self, root: &Path, project: &str, wanted: &str) -> Result<Target> {
        use cortex_core::workspace::worktrees;
        let mut bound = None;
        if let Some(store) = super::super::context::open(root, cortex_core::OpenMode::LiveReadOnly)?
        {
            bound = store
                .read(|db| {
                    let Some(draft) = worktrees::desktop_draft_for_checkout(db, project, wanted)?
                    else {
                        return Ok(None);
                    };
                    Ok(worktrees::owned_on(db, project, &draft)?.map(|w| (draft, w)))
                })
                .map_err(super::super::context::checkout_unavailable)?;
        }
        let trees = self.project_trees(root).await?;
        if let Some((draft, owned)) = bound {
            let listed = trees
                .iter()
                .skip(1)
                .find(|t| Path::new(t["path"].as_str().unwrap_or("")) == owned.path);
            let missing = !owned.path.exists() || listed.is_some_and(|t| t["prunable"] == true);
            return Ok(Target {
                branch: listed
                    .and_then(|t| t["branch"].as_str())
                    .map_or(owned.branch.clone(), str::to_owned),
                path: owned.path,
                draft: Some(draft),
                missing,
            });
        }
        for (i, tree) in trees.iter().enumerate() {
            let path = tree["path"].as_str().unwrap_or("");
            if checkout_id(project, path, i == 0) != wanted {
                continue;
            }
            if i == 0 {
                break;
            }
            return Ok(Target {
                path: PathBuf::from(path),
                branch: tree["branch"].as_str().unwrap_or("").to_owned(),
                draft: None,
                missing: tree["prunable"] == true || !Path::new(path).exists(),
            });
        }
        Err(refuse(
            "unknown_checkout",
            "That checkout is not part of this project.",
        ))
    }

    /// What discarding loses: uncommitted files, and commits no other branch or remote holds.
    async fn discard_facts(&mut self, root: &Path, target: &Target) -> Result<(u64, u64)> {
        let files = if target.missing {
            0
        } else {
            self.out(
                &target.path,
                &["status", "--porcelain", "--untracked-files=all"],
            )
            .await?
            .lines()
            .count() as u64
        };
        let commits = if target.branch.is_empty() {
            0
        } else {
            // With --branches the pattern is relative to refs/heads.
            let exclude = format!("--exclude={}", target.branch);
            let counted = self
                .out(
                    root,
                    &[
                        "rev-list",
                        "--count",
                        &format!("refs/heads/{}", target.branch),
                        "--not",
                        &exclude,
                        "--branches",
                        "--remotes",
                    ],
                )
                .await
                .unwrap_or_default();
            counted.trim().parse().unwrap_or(0)
        };
        Ok((files, commits))
    }

    /// The owner's confirmed deletion of one separate worktree.
    ///
    /// Without `discard` this is the careful path: a dirty worktree is refused and the branch
    /// stays. With `discard: true` (only the owner's explicit dialog choice sends it) the folder
    /// is removed with its uncommitted files, its branch is deleted with any unmerged commits,
    /// and the owner event and the task record name exactly what was discarded.
    pub(in crate::machine) async fn delete_worktree(
        &mut self,
        root: &Path,
        project: &str,
        state: &Path,
        p: &Value,
    ) -> Result<Value> {
        let wanted = p["checkoutId"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{project}:main"));
        if wanted == format!("{project}:main") || p["confirmed"] != true {
            return Err(refuse(
                "confirmation_required",
                "Only a confirmed separate worktree can be deleted.",
            ));
        }
        let discard = p["discard"] == true;
        let target = self.delete_target(root, project, &wanted).await?;
        if target.path == root {
            return Err(refuse(
                "main_checkout",
                "This is the project's own checkout, not a separate worktree. It cannot be deleted here.",
            ));
        }
        if !target.missing {
            // A task still writing here, or any process working inside the folder, comes first.
            if target.draft.is_some() {
                super::super::context::require_idle_checkout(root, project, &target.path)?;
            }
            if discard {
                if let Some((pid, name)) = processes_in(&target.path).into_iter().next() {
                    return Err(refuse(
                        "worktree_in_use",
                        format!(
                            "{} (process {pid}) is still running in this worktree. Stop it first, then delete the worktree.",
                            if name.is_empty() { "A program" } else { &name }
                        ),
                    ));
                }
            } else if !self.clean(&target.path).await? {
                return Err(refuse(
                    "dirty_worktree",
                    "This worktree has uncommitted work. Choose Delete and discard to remove it anyway.",
                ));
            }
        }
        let (files, commits) = if discard {
            self.discard_facts(root, &target).await?
        } else {
            (0, 0)
        };
        let folder = target.path.to_string_lossy().into_owned();
        if target.missing {
            // The folder is already gone: forget Git's record of it.
            let _ = self
                .success(root, &["worktree", "unlock", "--", &folder])
                .await;
            self.checked(root, args(&["worktree", "prune"])).await?;
        } else if discard {
            // Twice: a locked worktree needs the second force.
            self.checked(
                root,
                args(&["worktree", "remove", "--force", "--force", "--", &folder]),
            )
            .await?;
        } else {
            self.checked(root, args(&["worktree", "remove", "--", &folder]))
                .await?;
        }
        let mut branch_deleted = false;
        let mut branch_kept = Value::Null;
        if discard && !target.branch.is_empty() {
            let elsewhere = self
                .trees(root)
                .await?
                .into_iter()
                .find(|t| t["branch"] == target.branch.as_str());
            if let Some(other) = elsewhere {
                branch_kept = json!(format!(
                    "Branch {} is checked out in {} and was kept.",
                    target.branch,
                    other["path"].as_str().unwrap_or("another worktree")
                ));
            } else if self
                .success(root, &["branch", "-D", "--", &target.branch])
                .await?
            {
                branch_deleted = true;
            } else {
                branch_kept = json!(format!(
                    "Branch {} could not be deleted and was kept.",
                    target.branch
                ));
            }
        }
        let mut result = json!({"done":true,"deleted":true,"path":folder,"branch":target.branch,
            "folderWasMissing":target.missing});
        if discard {
            let facts = json!({"path":folder,"branch":target.branch,"files":files,"commits":commits,
                "branchDeleted":branch_deleted,"branchKept":branch_kept,
                "folderWasMissing":target.missing,"at":now_ms()});
            if let Some(draft) = &target.draft {
                self.record_discard(root, project, state, draft, &facts);
            }
            result["discarded"] = facts;
        }
        Ok(result)
    }

    /// Best effort after the folder is gone: the removal is already done and cannot be undone by
    /// a bookkeeping failure, so none is returned to the owner as a failed deletion.
    fn record_discard(
        &mut self,
        root: &Path,
        project: &str,
        state: &Path,
        draft: &str,
        facts: &Value,
    ) {
        if let Ok(Some(store)) =
            super::super::context::open(root, cortex_core::OpenMode::RuntimeValidate)
        {
            let _ = cortex_core::workspace::worktrees::record_owner_discard(
                &store, project, draft, facts,
            );
        }
        let Ok(_lock) = Lock::new(state, "machine.lock") else {
            return;
        };
        let Ok(mut saved) = product(state, project) else {
            return;
        };
        let Ok(path) = product_path(state, project) else {
            return;
        };
        if saved["tasks"][draft].is_object() {
            let record = &mut saved["tasks"][draft];
            record["integration"]["worktreeCleanup"] = json!("removed");
            record["work"] = json!("discard_confirmed");
            record["ownerDiscard"] = facts.clone();
            let _ = settings::write_json(&path, &saved);
        }
    }
}
