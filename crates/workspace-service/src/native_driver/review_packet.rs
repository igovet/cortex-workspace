//! Prepare a review outside the project writer lane. The assignment reserves
//! the checkout while its packet is built, but other tasks can commit events.
use super::{lifecycle, native_effects, ownership, recv, review, review_reading, NativeHost};
use crate::{native_change_set, native_project};
use cortex_core::workspace::worktrees::assignments::{self as checkouts, SnapshotDeferral};
use cortex_core::{lifecycle::completion, ownership::OwnerEpoch, scheduler, CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

type Manifest = BTreeMap<String, String>;

fn compare_inventory(
    private: &Manifest,
    private_index: &str,
    canonical: Option<&Manifest>,
    canonical_index: Option<&str>,
) -> Option<SnapshotDeferral> {
    let (Some(canonical), Some(canonical_index)) = (canonical, canonical_index) else {
        return Some(SnapshotDeferral::ObservationIncomplete);
    };
    if private == canonical && private_index == canonical_index {
        return None;
    }
    let (mut canonical_only, mut private_only, mut changed, mut empty) = (0, 0, 0, 0);
    for (path, state) in canonical {
        match private.get(path) {
            Some(other) if other == state => continue,
            Some(_) => changed += 1,
            None => canonical_only += 1,
        }
        empty += usize::from(state == "empty");
    }
    for (path, state) in private {
        if !canonical.contains_key(path) {
            private_only += 1;
            empty += usize::from(state == "empty");
        }
    }
    Some(SnapshotDeferral::InventoryMismatch {
        canonical_only,
        private_only,
        changed,
        empty_directory_differences: empty,
        index_changed: private_index != canonical_index,
    })
}

/// Both identifications use the exact same set of required paths. A missing
/// file is an explicit "absent" entry. A failed read is never treated as one.
fn compare_bound_paths(
    canonical: &Manifest,
    private: impl FnOnce() -> Manifest,
    earlier_hashes: &Manifest,
) -> Option<SnapshotDeferral> {
    let required = canonical.len();
    let unsupported = canonical
        .values()
        .filter(|value| *value != "absent" && !value.starts_with("file:"))
        .count();
    if unsupported != 0 {
        return Some(SnapshotDeferral::BoundPathsUnsupported {
            required,
            unsupported,
        });
    }
    let private = private();
    if canonical == &private {
        return None;
    }
    let (mut canonical_only, mut private_only, mut content_changed, mut mode_only) = (0, 0, 0, 0);
    let mut private_unsupported = 0;
    let mut canonical_changed_since_inventory = 0;
    fn digest(state: &str) -> Option<&str> {
        state
            .strip_prefix("file:")?
            .split_once(':')
            .map(|(_, hash)| hash)
    }
    for (path, state) in canonical {
        let other = private.get(path).map(String::as_str);
        if other == Some(state.as_str()) {
            continue;
        }
        if let Some(before) = earlier_hashes.get(path) {
            canonical_changed_since_inventory +=
                usize::from(digest(state) != Some(before.as_str()));
        }
        match other {
            Some("absent") => canonical_only += 1,
            Some(file) if file.starts_with("file:") => {
                if state == "absent" {
                    private_only += 1;
                } else if digest(state) == digest(file) {
                    mode_only += 1;
                } else {
                    content_changed += 1;
                }
            }
            _ => private_unsupported += 1,
        }
    }
    Some(SnapshotDeferral::BoundPathsMismatch {
        required,
        canonical_only,
        private_only,
        content_changed,
        mode_only,
        private_unsupported,
        canonical_changed_since_inventory,
    })
}

struct Observation {
    root: PathBuf,
    evidence: completion::EvidenceSnapshot,
    manifest: Option<Manifest>,
    hashes: Manifest,
}

impl Observation {
    fn draft(&self, db: &Connection, task: &str, node: &str) -> CoreResult<Value> {
        if let Some(mut packet) = lifecycle::outcome_review::packet(db, task, node, &self.hashes)? {
            if let Some(files) = packet["changed_files"]["files"].as_array_mut() {
                for file in files {
                    if file["path"]
                        .as_str()
                        .and_then(|path| self.evidence.task_files.get(path))
                        .is_some_and(|state| state == "absent")
                    {
                        file["change"] = json!("deleted");
                    }
                }
            }
            let excluded: Vec<_> = packet["read_scope"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|path| {
                    native_project::safe(path).is_err()
                        || native_project::protected(&self.root, path).is_some()
                })
                .map(str::to_owned)
                .collect();
            packet["read_scope_covers_change"] = json!(excluded.is_empty());
            packet["outside_read_scope"] = json!(excluded);
            // What the runtime's early checks did while the node's worker edited:
            // passed, failed or not run, each with its reason. It is not a
            // verification pass; the final run is complete.
            add_early_checks(&mut packet);
            review_reading(db, task, node, &mut packet)?;
            return Ok(packet);
        }
        let mut packet = lifecycle::reconciliation::review_packet_tx(
            db,
            task,
            node,
            self.manifest.as_ref(),
            self.evidence.ignored_digest.as_deref(),
            &self.hashes,
        )?;
        if let Some(check) = review::private_handoff::packet_check(
            db,
            task,
            self.manifest.is_some(),
            &self.hashes,
            self.evidence.project_digest.as_deref(),
        )? {
            // The owner decision binds the entire observed handoff to the review.
            packet.as_object_mut().unwrap().remove("review_binding");
            packet["private_handoff_review"] = check;
        }
        review_reading(db, task, node, &mut packet)?;
        let revision: i64 = db.query_row(
            "SELECT revision FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?;
        let replacements =
            cortex_core::lifecycle::review::pending_replacement_reviews(db, task, revision, node)?;
        if !replacements.is_empty() {
            packet["replacement_reviews"] = json!({
                "status":"pending",
                "instruction":"For each tuple, independently decide accept or reject and submit replacement_decisions. APPROVE requires a decision for every tuple; the original failed evidence remains unchanged.",
                "items":replacements,
            });
        }
        Ok(packet)
    }
}

/// Select the producer's report even when a sibling finished more recently.
fn add_early_checks(packet: &mut Value) {
    let producer = packet["outcome_review"]["execution_assignment"]
        .as_str()
        .unwrap_or_default();
    packet["early_checks"] = crate::native_early_checks::shared().report(producer);
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    fn manifest(entries: &[(&str, &str)]) -> Manifest {
        entries
            .iter()
            .map(|(path, state)| (path.to_string(), state.to_string()))
            .collect()
    }

    #[test]
    fn private_review_inventory_distinguishes_index_content_and_missing_observations() {
        let private = manifest(&[
            ("private.txt", "secret-before"),
            ("removed/", "empty"),
            ("kept", "same"),
        ]);
        let canonical = manifest(&[
            ("private.txt", "secret-after"),
            ("added", "new"),
            ("kept", "same"),
        ]);
        let failure = compare_inventory(&private, "i", Some(&canonical), Some("i")).unwrap();
        assert_eq!(
            json!(failure),
            json!({"reason":"review_snapshot_inventory_mismatch","comparison":{
                "canonical_only":1,"private_only":1,"changed":1,
                "empty_directory_differences":1,"index_changed":false}})
        );
        assert!(compare_inventory(&private, "i", Some(&private), Some("i")).is_none());
        assert!(matches!(
            compare_inventory(&private, "i", Some(&private), Some("j")),
            Some(SnapshotDeferral::InventoryMismatch {
                index_changed: true,
                changed: 0,
                ..
            })
        ));
        for (files, index) in [(None, Some("i")), (Some(&private), None)] {
            assert!(matches!(
                compare_inventory(&private, "i", files, index),
                Some(SnapshotDeferral::ObservationIncomplete)
            ));
        }
    }

    #[test]
    fn private_review_bound_path_counts_distinguish_drift_without_disclosing_paths() {
        let canonical = manifest(&[
            ("private.txt", "file:644:after"),
            ("deleted", "absent"),
            ("added", "file:644:new"),
            ("executable", "file:755:script"),
            ("unavailable", "file:644:readable"),
            ("same", "absent"),
        ]);
        let private = manifest(&[
            ("private.txt", "file:644:before"),
            ("deleted", "file:644:old"),
            ("added", "absent"),
            ("executable", "file:644:script"),
            ("unavailable", "meta:details"),
            ("same", "absent"),
        ]);
        let earlier = manifest(&[("private.txt", "before"), ("executable", "script")]);
        let failure = compare_bound_paths(&canonical, || private, &earlier).unwrap();
        assert_eq!(
            json!(failure),
            json!({"reason":"review_snapshot_bound_paths_mismatch","comparison":{
                "required":6,"canonical_only":1,"private_only":1,"mode_only":1,
                "content_changed":1,"private_unsupported":1,"canonical_changed_since_inventory":1}})
        );
        assert!(compare_bound_paths(&canonical, || canonical.clone(), &earlier).is_none());
        let unsupported = manifest(&[("sensitive", "link:target")]);
        let failure = compare_bound_paths(&unsupported, || unreachable!(), &earlier).unwrap();
        assert_eq!(
            json!(failure),
            json!({"reason":"review_snapshot_bound_paths_unsupported",
                "comparison":{"required":1,"unsupported":1}})
        );
    }

    #[test]
    fn symbol_hints_follow_the_required_files_of_this_review_slice() {
        let draft = json!({
            "review_binding":{"kind":"task_files","paths":["a.rs","b.rs","context.rs"]},
            "changed_files":{"files":[
                {"path":"a.rs","required":true},{"path":"context.rs","required":false}
            ]}
        });
        let mut seeds: Vec<_> = (0..=crate::native_code_intel::LINES)
            .map(|n| json!({"qn":format!("p.foreign{n}"),"file":"other.rs"}))
            .collect();
        seeds.extend([
            json!({"qn":"p.context","file":"context.rs"}),
            json!({"qn":"p.sibling","file":"b.rs"}),
            json!({"qn":"p.own","file":"a.rs"}),
        ]);
        let graph = json!({"seeds":seeds,"seed_total":seeds.len(),
            "impacted":[{"qn":"p.caller","via_qn":"p.own","hop":1}],"seed_has_more":true});
        let symbols = |packet: &Value| {
            crate::native_code_intel::affected_symbols(&graph, "p", symbol_paths(packet).as_ref())
        };
        let scoped = symbols(&draft).unwrap();
        assert_eq!(
            scoped["lines"],
            json!(["low own [?] a.rs:0, direct callers (1): caller"])
        );
        assert!(scoped.get("changed_symbols").is_none());
        assert_eq!(scoped["truncated"], true);
        assert!(symbols(&json!({"review_binding":{"kind":"task_files","paths":[]}})).is_none());
        let broad = symbols(&json!({"review_binding":{"kind":"checkout"}})).unwrap();
        assert_eq!(broad["changed_symbols"], seeds.len());
        assert_eq!(broad["truncated"], true);
    }

    #[test]
    fn only_a_task_file_binding_tolerates_unrelated_destination_changes() {
        assert!(review_binds_task_files(
            &json!({"review_binding":{"kind":"task_files","paths":["a.rs"]}})
        ));
        assert!(!review_binds_task_files(
            &json!({"review_binding":{"kind":"checkout","reason":"turn_outcome_unknown"}})
        ));
        assert!(!review_binds_task_files(&json!({})));
    }
}

#[cfg(test)]
mod early_check_tests {
    use super::*;
    use crate::native_early_checks::{shared, Target};

    #[tokio::test]
    async fn a_node_review_packet_carries_the_early_check_report() {
        let root = std::env::temp_dir().join(format!(
            "packet-early-{}",
            native_effects::identity().unwrap()
        ));
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/a.md"), "x").unwrap();
        let task = format!("packet-{}", native_effects::identity().unwrap());
        let mut packet = json!({"node_review":{}, "outcome_review":{"execution_assignment":task}});
        add_early_checks(&mut packet);
        assert_eq!(packet["early_checks"]["status"], "not_run");
        assert_eq!(packet["early_checks"]["verification_evidence"], false);
        assert!(packet["early_checks"]
            .get("final_full_suite_required")
            .is_none());
        let check: Vec<String> = ["cargo", "test", "-p", "a"].map(String::from).to_vec();
        shared().register(
            &task,
            Target {
                root,
                logical: None,
            },
            vec![check],
            None,
        );
        shared().note_change(&task, ["docs/a.md".to_owned()]);
        add_early_checks(&mut packet);
        assert_eq!(
            packet["early_checks"]["declared_checks"]["not_run"][0]["reason"],
            "docs_only"
        );
        shared().stop(&task);
    }
}

#[cfg(test)]
pub(crate) fn draft_for_test(
    db: &Connection,
    task: &str,
    node: &str,
    root: PathBuf,
    evidence: completion::EvidenceSnapshot,
) -> CoreResult<Value> {
    Observation {
        root,
        evidence,
        manifest: None,
        hashes: Manifest::new(),
    }
    .draft(db, task, node)
}

/// Whether the review binds its task's own files instead of the whole
/// checkout. Only then may unrelated files of the destination differ from the
/// private snapshot: the bound and required files are compared byte for byte,
/// and a whole-checkout binding still needs the complete inventory to match.
fn review_binds_task_files(draft: &Value) -> bool {
    draft["review_binding"]["kind"] == "task_files"
}

fn symbol_paths(draft: &Value) -> Option<BTreeSet<&str>> {
    review_binds_task_files(draft).then(|| {
        draft["changed_files"]["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|file| file["required"] == true)
            .filter_map(|file| file["path"].as_str())
            .collect()
    })
}

struct Prepared {
    packet: Value,
    scope: Manifest,
    required_bytes: Option<usize>,
}

fn prepare(
    observation: &mut Observation,
    draft: &Value,
    base: Option<&str>,
    #[cfg(test)] barrier: Option<crate::native_sessions::ReviewPacketBarrier>,
) -> Option<Prepared> {
    let bound_paths: BTreeSet<String> = draft["review_binding"]["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let paths: BTreeSet<String> = draft["changed_files"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| file["path"].as_str())
        .map(str::to_owned)
        .chain(bound_paths.iter().cloned())
        .chain(["audio", "transcript"].into_iter().filter_map(|field| {
            draft["private_handoff_review"][field]
                .as_str()
                .map(str::to_owned)
        }))
        .collect();
    let scope = paths
        .into_iter()
        .map(|path| {
            let version = native_change_set::metadata(&observation.root, &path);
            (path, version)
        })
        .collect();
    let mut packet = draft.clone();
    let required_bytes =
        native_project::prepare_review_lines(&observation.root, base, &mut packet).ok()?;
    #[cfg(test)]
    if let Some((prepared, proceed)) = barrier {
        let _ = prepared.send(());
        let _ = proceed.blocking_recv();
    }
    observation.evidence.task_files = native_change_set::identify(&observation.root, bound_paths);
    Some(Prepared {
        packet,
        scope,
        required_bytes,
    })
}

fn active(
    db: &Connection,
    task: &str,
    owner: &OwnerEpoch,
    revision: i64,
    node: &str,
    assignment: &str,
) -> CoreResult<bool> {
    ownership::check_tx(db, task, owner)?;
    let running: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND t.revision=? AND n.revision=t.revision AND n.node_id=?
           AND n.assignment_ref=? AND n.status='running'
           AND ((n.stage='review' AND t.state='REVIEWING') OR (n.stage='outcome_review' AND t.state='EXECUTING'))
           AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p
               WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref))",
        (task, revision, node, assignment),
        |row| row.get(0),
    )?;
    Ok(running
        && !lifecycle::automatic::held(db, task)?
        && (lifecycle::outcome_review::scoped_assignment(db, task, assignment)?
            || checkouts::review_selected(db, task, assignment)?
            || scheduler::policy::review_writer_tx(db, task)?.is_none()))
}

fn recorded(db: &Connection, task: &str, assignment: &str) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db.query_row(
        "SELECT payload_json FROM runtime_events
         WHERE task_id=? AND type='REVIEW_PACKET' AND json_extract(payload_json,'$.assignment_ref')=?
         ORDER BY id DESC LIMIT 1",
        (task, assignment),
        |row| row.get(0),
    ).optional()?;
    raw.map(|raw| {
        let mut event: Value = serde_json::from_str(&raw)?;
        Ok(event["packet"].take())
    })
    .transpose()
}

impl NativeHost {
    async fn defer_review_snapshot(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        assignment: &str,
        reason: SnapshotDeferral,
    ) -> CoreResult<()> {
        let (t, o, a) = (task.to_owned(), owner.clone(), assignment.to_owned());
        let state = self.workspace_state.clone();
        recv(self.executor.publication(move |store| {
            store.write(|db| checkouts::defer_snapshot(db, &t, &o, &a, reason))?;
            if let Some(state) = state {
                if let Err(error) =
                    crate::machine::cleanup_review_checkout(store, &state, &t, &o, &a)
                {
                    eprintln!(
                        "workspace-service: unlaunched review checkout remains retained ({})",
                        error.code()
                    );
                }
            }
            Ok(())
        })?)
        .await
    }

    pub(super) async fn prepare_review_packet(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
        node: &str,
        assignment: &str,
    ) -> CoreResult<Option<Value>> {
        let (t, o, n, a) = (
            task.to_owned(),
            owner.clone(),
            node.to_owned(),
            assignment.to_owned(),
        );
        let Some((existing, scoped, private)) = recv(self.executor.read(move |db| {
            if !active(db, &t, &o, revision, &n, &a)? {
                return Ok(None);
            }
            Ok(Some((
                recorded(db, &t, &a)?,
                lifecycle::outcome_review::queued(db, &t, &n)?,
                checkouts::review_selected(db, &t, &a)?,
            )))
        })?)
        .await?
        else {
            return Ok(None);
        };
        if let Some(packet) = &existing {
            crate::native_command_credential::PublicationGuard::load(&self.root)?.check(packet)?;
            return Ok(existing);
        }

        let canonical = self.execution_checkout(task, owner).await?;
        let checkout = if private {
            let (t, o, a) = (task.to_owned(), owner.clone(), assignment.to_owned());
            let state = self.workspace_state.clone();
            let Some(snapshot) = recv(self.executor.publication(move |store| {
                crate::machine::prepare_review_checkout(store, state.as_deref(), &t, &o, &a)
            })?)
            .await?
            else {
                return Ok(None);
            };
            snapshot
        } else {
            canonical.clone()
        };
        let root = checkout.path().to_owned();
        let (mut evidence, manifest, hashes, private_index) = if let Some(scoped) = scoped {
            let paths = serde_json::from_value(scoped["paths"].clone())?;
            let root = root.clone();
            let states =
                tokio::task::spawn_blocking(move || native_change_set::identify(&root, paths))
                    .await
                    .map_err(|_| CoreError::Refused("native_effect_unavailable"))?;
            let hashes = states
                .iter()
                .filter_map(|(path, state)| {
                    let (_, digest) = state.strip_prefix("file:")?.split_once(':')?;
                    Some((path.clone(), digest.to_owned()))
                })
                .collect();
            (
                completion::EvidenceSnapshot {
                    task_files: states,
                    ..Default::default()
                },
                None,
                hashes,
                None,
            )
        } else if private {
            match native_effects::observe_review_manifest_with_index(root.clone()).await {
                Err(error) if error.code() == "project_unobservable_changed_while_reading" => {
                    return Ok(None)
                }
                observation => observation?,
            }
        } else {
            match native_effects::observe_review_manifest(root.clone()).await {
                Err(error) if error.code() == "project_unobservable_changed_while_reading" => {
                    return Ok(None)
                }
                observation => {
                    let (evidence, manifest, hashes) = observation?;
                    (evidence, manifest, hashes, None)
                }
            }
        };
        evidence.checkout_evidence = canonical.evidence(owner.epoch);
        let mut inventory_failure = None;
        let mut canonical_hashes = Manifest::new();
        if private {
            let (current, canonical_manifest, raw, canonical_index) =
                match native_effects::observe_review_manifest_with_index(
                    canonical.path().to_owned(),
                )
                .await
                {
                    Ok(observed) => observed,
                    // An independent writer changed a file during the read. The
                    // snapshot is intact; observe the destination again.
                    Err(error) if error.code() == "project_unobservable_changed_while_reading" => {
                        return Ok(None)
                    }
                    Err(_) => {
                        self.defer_review_snapshot(
                            task,
                            owner,
                            assignment,
                            SnapshotDeferral::CanonicalUnobservable,
                        )
                        .await?;
                        return Ok(None);
                    }
                };
            let (Some(private_digest), Some(canonical_digest), Some(mut source)) = (
                evidence.project_digest.as_ref(),
                current.project_digest.as_ref(),
                checkout.evidence(owner.epoch),
            ) else {
                self.defer_review_snapshot(
                    task,
                    owner,
                    assignment,
                    SnapshotDeferral::BindingUnavailable,
                )
                .await?;
                return Ok(None);
            };
            let (Some(private_manifest), Some(index)) = (&manifest, private_index.as_deref())
            else {
                self.defer_review_snapshot(
                    task,
                    owner,
                    assignment,
                    SnapshotDeferral::ObservationIncomplete,
                )
                .await?;
                return Ok(None);
            };
            if evidence.head != current.head {
                self.defer_review_snapshot(task, owner, assignment, SnapshotDeferral::HeadMismatch)
                    .await?;
                return Ok(None);
            }
            inventory_failure = compare_inventory(
                private_manifest,
                index,
                canonical_manifest.as_ref(),
                canonical_index.as_deref(),
            );
            canonical_hashes = raw;
            // Git refs differ. Keep both observed digests with the exact source
            // checkout. Its inventory matched the destination in full, or at every file the review binds.
            source["source_digest"] = json!(private_digest);
            source["canonical_digest"] = json!(canonical_digest);
            source["index_digest"] = json!(private_index);
            source["ignored_digest"] = json!(evidence.ignored_digest);
            source["canonical_ignored_digest"] = json!(current.ignored_digest);
            evidence.review_checkout_evidence = Some(source);
            evidence.project_digest = current.project_digest;
            evidence.ignored_digest = current.ignored_digest;
        }
        let observation = Observation {
            root,
            evidence,
            manifest,
            hashes,
        };
        // Build the logical packet from one read snapshot. The final transaction
        // compares this draft to current records before publishing its enrichment.
        let (t, o, n, a) = (
            task.to_owned(),
            owner.clone(),
            node.to_owned(),
            assignment.to_owned(),
        );
        let Some((observation, draft, base)) = recv(self.executor.read(move |db| {
            if !active(db, &t, &o, revision, &n, &a)? {
                return Ok(None);
            }
            let draft = observation.draft(db, &t, &n)?;
            let base = native_project::review_base(db, &t, &draft)?;
            Ok(Some((observation, draft, base)))
        })?)
        .await?
        else {
            return Ok(None);
        };
        if private {
            let required = draft["changed_files"]["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|file| file["required"] == true)
                .filter_map(|file| file["path"].as_str())
                .chain(
                    draft["review_binding"]["paths"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str),
                )
                .map(str::to_owned)
                .collect::<BTreeSet<_>>();
            let canonical_root = canonical.path().to_owned();
            let private_root = observation.root.clone();
            let deferral = if let Some(reason) =
                inventory_failure.filter(|_| !review_binds_task_files(&draft))
            {
                Some(reason)
            } else {
                tokio::task::spawn_blocking(move || {
                    let expected = native_change_set::identify(&canonical_root, required.clone());
                    compare_bound_paths(
                        &expected,
                        || native_change_set::identify(&private_root, required),
                        &canonical_hashes,
                    )
                })
                .await
                .map_err(|_| CoreError::Refused("native_effect_unavailable"))?
            };
            if let Some(reason) = deferral {
                self.defer_review_snapshot(task, owner, assignment, reason)
                    .await?;
                return Ok(None);
            }
        }

        let base_commit = base.clone();
        #[cfg(test)]
        let barrier = self.review_packet_barrier.lock().unwrap().take();
        let (observation, draft, prepared) = tokio::task::spawn_blocking(move || {
            let mut observation = observation;
            let prepared = prepare(
                &mut observation,
                &draft,
                base.as_deref(),
                #[cfg(test)]
                barrier,
            );
            (observation, draft, prepared)
        })
        .await
        .map_err(|_| CoreError::Refused("native_effect_unavailable"))?;
        let Some(Prepared {
            mut packet,
            scope,
            required_bytes,
        }) = prepared
        else {
            return Ok(None);
        };
        // The graph's view of the diff: changed symbols, their risk and direct callers.
        // Left out, with a recorded reason, whenever the graph cannot say.
        let intel = crate::native_code_intel::scoped_facts(
            &self.mcp,
            &observation.root,
            base_commit.as_deref(),
            true,
            false,
            symbol_paths(&draft).as_ref(),
        )
        .await;
        if let Some(section) = intel.affected {
            packet["affected_symbols"] = section;
        }
        crate::native_code_intel::record_skipped(
            &self.executor,
            task,
            "review_packet",
            &intel.skipped,
        )
        .await;

        let (t, o, n, a) = (
            task.to_owned(),
            owner.clone(),
            node.to_owned(),
            assignment.to_owned(),
        );
        recv(self.executor.publication(move |store| {
            store.write(|db| {
                if !active(db, &t, &o, revision, &n, &a)? {
                    return Ok(None);
                }
                let guard = crate::native_command_credential::PublicationGuard::load(
                    store.key().checkout_root(),
                )?;
                if let Some(existing) = recorded(db, &t, &a)? {
                    guard.check(&existing)?;
                    return Ok(Some(existing));
                }
                if !cortex_core::workspace::worktrees::receipt_matches(
                    db,
                    &t,
                    observation
                        .evidence
                        .checkout_evidence
                        .as_ref()
                        .unwrap_or(&Value::Null),
                    true,
                )? || observation.draft(db, &t, &n)? != draft
                {
                    return Ok(None);
                }

                let binding = packet
                    .as_object_mut()
                    .and_then(|packet| packet.remove("review_binding"))
                    .unwrap_or(Value::Null);
                let risk =
                    cortex_core::strategy::review_strategy(db, &t, &mut packet, required_bytes)?;
                let scoped = lifecycle::outcome_review::scoped_assignment(db, &t, &a)?;
                if !scoped {
                    completion::mark_reviewed_before(db, &t, &a, &mut packet)?;
                }
                // Read only inode metadata here. Any changed path invalidates the
                // draft, and the next advance iteration samples current content.
                if !scope.iter().all(|(path, version)| {
                    native_change_set::metadata(&observation.root, path) == *version
                }) {
                    return Ok(None);
                }

                let event = json!({"assignment_ref":a,"node":n,"packet":packet,"binding":binding});
                guard.check(&event)?;
                lifecycle::event_tx(db, &t, "REVIEW_PACKET", event)?;
                if !scoped {
                    review::escalate_for_observed_risk_tx(db, &t, risk)?;
                }
                completion::start_review_tx(db, &t, &a, &observation.evidence)?;
                Ok(Some(packet))
            })
        })?)
        .await
    }
}
