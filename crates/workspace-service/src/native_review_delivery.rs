//! Inline delivery with a review coverage refusal. A reviewer refused
//! `review_file_coverage_required` or `review_predecessor_reports_required` gets the
//! current pages of what is missing in the refusal itself, recorded as a read on its
//! own channel exactly as the matching `project_read` / `read_report` call would
//! record it, so the next submission passes without another round of reads.
//! The delivery adds no authority: only a changed file of the review that the
//! reviewer may read (the refusal item names it as a missing read, never as outside
//! its read scope) and that is not a protected path, and only a report the review
//! packet itself requires. A bounded budget applies; whatever it does not reach
//! stays named in `missing` and the next refusal continues where this one stopped.
use cortex_core::{
    channels::{Credential, Identity},
    CoreResult, Store,
};
use serde_json::{json, Value};
use std::path::Path;

/// Content bytes delivered inline by one refusal.
const INLINE_BYTES: usize = 64_000;
/// Files (or reports) delivered by one refusal.
const MAX_ITEMS: usize = 12;
const READ_REASON: &str = "current complete read is missing or stale";

/// The inline delivery for a refusal `code` naming `missing`, or `None` when the
/// code carries none or nothing could be delivered.
pub(super) fn inline(
    store: &Store,
    c: &Credential,
    i: &Identity,
    root: &Path,
    scoped: bool,
    code: &str,
    missing: &[String],
) -> Option<Value> {
    // An execution worker refused `required_reports_unread` gets the unread pages of
    // its required reports the same way, recorded as the matching `read_report` reads.
    if code == "required_reports_unread" && i.stage.as_deref() == Some("execution") {
        let (digests, delivered) = required(store, c, i);
        if delivered.is_empty() && digests.is_empty() {
            return None;
        }
        return Some(
            json!({"delivered_as_read":true,"digests":digests,"items":delivered,
            "note":"Each required report was delivered to you as a digest and counts as read, except the essential sections the digest names; those pages were read for you and count as read. A section requirement and anything not delivered stays listed in missing and the next refusal continues where this one stopped. Submit the same result again."}),
        );
    }
    if i.stage.as_deref() != Some("review") {
        return None;
    }
    let delivered = match code {
        "review_file_coverage_required" | "review_project_revision_changed" => {
            files(store, c, i, root, scoped, missing)
        }
        "review_predecessor_reports_required" => reports(store, c, i, missing),
        _ => return None,
    };
    if delivered.is_empty() {
        return None;
    }
    let note = if code == "review_project_revision_changed" {
        "These pages are from the rebound checkout and count as read. Assess the new bytes, finish anything still missing, and submit your current verdict with a fresh request key."
    } else {
        "These pages were read for you on this channel and count as read. Assess the delivered pages and finish any remaining reads before resubmitting."
    };
    Some(json!({"delivered_as_read":true,"items":delivered,"note":note}))
}

fn files(
    store: &Store,
    c: &Credential,
    i: &Identity,
    root: &Path,
    scoped: bool,
    missing: &[String],
) -> Vec<Value> {
    let binding = if scoped && root != store.key().checkout_root() {
        match crate::native_project::checkout_binding(store, i) {
            Ok(Some(b)) => Some(b),
            _ => return Vec::new(),
        }
    } else {
        None
    };
    let mut out = Vec::new();
    let mut spent = 0usize;
    let mut items = 0usize;
    for item in missing {
        if spent >= INLINE_BYTES || items >= MAX_ITEMS {
            break;
        }
        let Some(path) = item
            .strip_suffix(&format!(" ({READ_REASON})"))
            .filter(|p| !p.is_empty())
        else {
            continue;
        };
        if crate::native_project::safe(path).is_err()
            || crate::native_project::review_protected(root, path)
        {
            continue;
        }
        let Some(sha) = crate::native_project::current_sha256(root, path) else {
            continue;
        };
        items += 1;
        let _ = read_file(
            store,
            c,
            i,
            root,
            scoped,
            binding.as_ref(),
            path,
            &sha,
            &mut spent,
            &mut out,
        );
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn read_file(
    store: &Store,
    c: &Credential,
    i: &Identity,
    root: &Path,
    scoped: bool,
    binding: Option<&Value>,
    path: &str,
    sha: &str,
    spent: &mut usize,
    out: &mut Vec<Value>,
) -> CoreResult<()> {
    // Continue after the lines this channel already read of these exact bytes.
    let state = crate::native_project::read_state(store, i, c, path, binding)?
        .filter(|v| {
            v["sha256"] == sha && !cortex_core::lifecycle::completion::property_only_receipt(v)
        })
        .unwrap_or(Value::Null);
    if state["complete"] == true {
        return Ok(());
    }
    let seen: std::collections::HashSet<u64> = state["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .collect();
    let mut offset = (1u64..).find(|n| !seen.contains(n)).unwrap_or(1);
    // Let project_read resume the contiguous prefix of a split line on
    // this channel, including when a previous refusal exhausted its budget.
    let mut column = Value::Null;
    loop {
        let reply = crate::native_project::execute(
            store,
            i,
            c,
            "project_read",
            &json!({"path":path,"offset":offset,"column":column}),
            false,
            root,
            scoped,
        )?;
        let page = &reply["structuredContent"];
        // An image or bytes without text are recorded by identity; nothing to show.
        let has_image = reply["content"]
            .as_array()
            .is_some_and(|b| b.iter().any(|b| b["type"] == "image"));
        if page["binary"] == true || has_image {
            out.push(json!({"path":path,"sha256":sha,"delivered":"identity_only",
                "reason":"no reviewable text (binary or image); recorded as read by its exact bytes"}));
            return Ok(());
        }
        let content = page["content"].as_str().unwrap_or_default();
        *spent += content.len();
        let next = page["next_offset"]
            .as_u64()
            .filter(|_| page["read_coverage_complete"] != true);
        let mut entry = json!({"path":path,"sha256":page["sha256"],"start_line":page["start_line"],
            "end_line":page["end_line"],"total_lines":page["total_lines"],"content":content});
        if next.is_some() {
            entry["next_offset"] = page["next_offset"].clone();
            entry["next_column"] = page["next_column"].clone();
        }
        out.push(entry);
        let Some(next) = next else {
            return Ok(());
        };
        if *spent >= INLINE_BYTES {
            return Ok(());
        }
        offset = next;
        column = page["next_column"].clone();
    }
}

fn reports(store: &Store, c: &Credential, i: &Identity, missing: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut spent = 0usize;
    let outstanding = crate::native_results::predecessor_reading(store, c, i, &Value::Null)
        .map(|(unread, _)| unread)
        .unwrap_or_default();
    for id in missing.iter().take(MAX_ITEMS) {
        if spent >= INLINE_BYTES {
            break;
        }
        let resume = outstanding
            .iter()
            .find(|report| report["report_id"] == id.as_str())
            .and_then(|report| report["next_cursor"].as_str());
        let mut args = match resume {
            Some(cursor) => json!({"cursor":cursor}),
            None => json!({"report_id":id}),
        };
        let mut pages = 0;
        loop {
            let Ok(page) = crate::native_documents::execute(store, c, i, "read_report", &args)
            else {
                break;
            };
            // A deferred oversized reply carries no body; leave the report listed.
            let Some(markdown) = page["markdown"].as_str() else {
                break;
            };
            spent += markdown.len();
            let next = page["next_cursor"].clone();
            out.push(
                json!({"report_id":id,"markdown":markdown,"next_cursor":next,
                "sha256":page["sha256"],"total_characters":page["total_characters"]}),
            );
            let Some(cursor) = next.as_str() else {
                break;
            };
            // Continue the linked report within the page cap.
            pages += 1;
            if pages >= 25 {
                break;
            }
            args = json!({"cursor":cursor});
        }
    }
    out
}

/// Content bytes of required-report pages delivered inline to an execution worker:
/// planner-specified sections and the essential sections a digest names. Whole
/// reports are delivered as digests and add none.
const REQUIRED_INLINE_BYTES: usize = 16_000;

/// The text of a report edition, read directly (no receipt), for section anchors
/// only. `None` when it cannot be read; the digest then has no anchors.
fn report_text(store: &Store, i: &Identity, id: &str) -> Option<String> {
    let filename: String = store
        .read(|db| {
            Ok(rusqlite::OptionalExtension::optional(db.query_row(
                "SELECT filename FROM reports WHERE task_id=? AND id=? AND kind='report'",
                (&i.task, id),
                |r| r.get::<_, String>(0),
            ))?)
        })
        .ok()??;
    if filename.contains('/') || filename.contains("..") {
        return None;
    }
    std::fs::read_to_string(store.key().directory().join(&i.task).join(filename)).ok()
}

/// Read `start..end` of a required report through `read_report`, each page the
/// recorded read, into `out`.
#[allow(clippy::too_many_arguments)]
fn read_range(
    store: &Store,
    c: &Credential,
    i: &Identity,
    id: &str,
    start: u64,
    end: u64,
    spent: &mut usize,
    out: &mut Vec<Value>,
) {
    let mut args = if start == 0 {
        json!({"report_id":id})
    } else {
        json!({"report_id":id,"start":start})
    };
    for _ in 0..25 {
        let Ok(page) = crate::native_documents::execute(store, c, i, "read_report", &args) else {
            break;
        };
        let Some(markdown) = page["markdown"].as_str() else {
            break;
        };
        *spent += markdown.len();
        let next = page["next_cursor"].clone();
        out.push(
            json!({"report_id":id,"markdown":markdown,"next_cursor":next,
            "sha256":page["sha256"],"total_characters":page["total_characters"],
            "start_character":page["start_character"],"end_character":page["end_character"]}),
        );
        let reached = page["end_character"].as_u64().is_some_and(|got| got >= end);
        let Some(cursor) = next
            .as_str()
            .filter(|_| !reached && *spent < REQUIRED_INLINE_BYTES)
        else {
            break;
        };
        args = json!({"cursor":cursor});
    }
}

/// What the execution worker's pending required reports are delivered as, recorded
/// by the runtime on its own channel and attempt: for each whole report its digest
/// (with the receipt that satisfies the requirement except for the essential
/// sections the digest names), and the pages of the essential sections and of any
/// planner-specified section, read through `read_report` so each page is the
/// recorded read. The full report text stays readable with `read_report`.
fn required(store: &Store, c: &Credential, i: &Identity) -> (Vec<Value>, Vec<Value>) {
    let pending = store
        .read(|db| crate::native_results::required_report_preflight(store, db, &c.channel_id, i))
        .unwrap_or_default();
    let (mut digests, mut pages) = (Vec::new(), Vec::new());
    let mut spent = 0usize;
    for item in pending.iter().take(MAX_ITEMS) {
        let Some(id) = item["report_id"]
            .as_str()
            .filter(|_| item["reason"].is_null())
        else {
            continue;
        };
        if spent >= REQUIRED_INLINE_BYTES {
            break;
        }
        if let Some(end) = item["section"]["end"].as_u64() {
            // A planner-specified section is the required reading itself.
            let start = item["missing_characters"][0]["start"].as_u64().unwrap_or(0);
            read_range(store, c, i, id, start, end, &mut spent, &mut pages);
            continue;
        }
        let ranges: Vec<(u64, u64)> = if item["digest_essential"] == true {
            item["missing_characters"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r["start"].as_u64().zip(r["end"].as_u64()))
                .collect()
        } else {
            let sha = item["sha256"].as_str().unwrap_or_default();
            let text = report_text(store, i, id);
            let Ok((digest, essential)) = store.read(|db| {
                cortex_core::report_digest::build(db, &i.task, id, sha, text.as_deref())
            }) else {
                continue;
            };
            let Some(assignment) = i.assignment.as_deref() else {
                continue;
            };
            let payload = json!({"assignment_ref":assignment,"channel_id":c.channel_id,
                "attempt":i.attempt,"report_id":id,"sha256":sha,
                "essential":essential.iter().map(|(s, e)| json!({"start":s,"end":e})).collect::<Vec<_>>(),
                "digest_characters":digest.to_string().chars().count()});
            let task = i.task.clone();
            let recorded = store.write(|db| {
                cortex_core::lifecycle::event_tx(
                    db,
                    &task,
                    cortex_core::required_reports::DIGEST_EVENT,
                    payload,
                )
                .map(|_| ())
            });
            if recorded.is_err() {
                continue;
            }
            digests.push(digest);
            essential
        };
        for (start, end) in ranges {
            read_range(store, c, i, id, start, end, &mut spent, &mut pages);
        }
    }
    (digests, pages)
}

/// The required reports of an execution assignment delivered at dispatch: a digest
/// of each whole report plus the pages of its essential and specified sections, so
/// the first submission needs no refusal round. Bounded; whatever is not reached
/// stays required and unread.
pub(super) fn at_dispatch(store: &Store, c: &Credential, i: &Identity) -> Option<Value> {
    if i.stage.as_deref() != Some("execution") {
        return None;
    }
    let (digests, delivered) = required(store, c, i);
    (!digests.is_empty() || !delivered.is_empty()).then(|| json!({"delivered_as_read":true,
        "digests":digests,"items":delivered,
        "note":"Each digest was built by the runtime from the report's recorded result and headings; receiving it counts as reading that report, except for the essential sections it names, whose pages are in items and count as read. A digest is not the report: use read_report with report_id (and start for a section) when you need the full text. A page in items whose entry has next_cursor was not delivered to its end: read the rest with read_report before submitting."}))
}

/// The refusal reply with its inline delivery attached (and the message naming it).
pub(super) fn attach(mut reply: Value, delivery: Value) -> Value {
    // Keep an incomplete inline page actionable without inventing a new
    // protocol. The project_read reply already carries the exact continuation
    // offset and column. Surface those values in a bounded list so the worker
    // can issue the matching next read on the same channel.
    let mut delivery = delivery;
    if let Some(items) = delivery["items"].as_array() {
        // Mark each path before checking its cursor. A final page without
        // a cursor supersedes every earlier continuation for that path.
        let mut seen = std::collections::HashSet::new();
        let mut next_reads: Vec<Value> = items
            .iter()
            .rev()
            .filter_map(|item| {
                let path = item["path"].as_str()?;
                if !seen.insert(path) {
                    return None;
                }
                let offset = item["next_offset"].as_u64()?;
                Some(json!({
                    "path": path,
                    "offset": offset,
                    "column": item["next_column"].as_u64().unwrap_or(1),
                }))
            })
            .collect();
        next_reads.reverse();
        next_reads.truncate(8);
        if !next_reads.is_empty() {
            delivery["next_reads"] = json!(next_reads);
        }
    }
    reply["structuredContent"]["inline_reads"] = delivery;
    let text = reply["structuredContent"].to_string();
    reply["content"] = json!([{"type":"text","text":text}]);
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex_core::{
        channels,
        lifecycle::TaskMachine,
        store::documents::{Publication, Publisher},
        OpenMode, ProjectKey, StoreChannel,
    };
    use std::os::unix::fs::PermissionsExt;

    fn reviewer() -> (std::path::PathBuf, Store, Identity, Credential) {
        let root = std::env::temp_dir().join(format!(
            "review-delivery-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "review", "owner")
            .unwrap();
        let c = store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1", [])?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[\"**\"]','review','running','ar',NULL)", [])?;
                let c = channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "ar" })?;
                channels::bind_session_tx(db, &c, "engine")?;
                Ok(c)
            })
            .unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        (root, store, i, c)
    }

    fn missing(path: &str) -> String {
        format!("{path} ({READ_REASON})")
    }

    #[test]
    fn inline_resumes_a_split_line_and_stops_at_recorded_coverage() {
        let (root, store, i, c) = reviewer();
        let path = "split.rs";
        std::fs::write(
            root.join(path),
            format!("{}tail\nalready read\n", "x".repeat(2000)),
        )
        .unwrap();
        for offset in [2, 1] {
            crate::native_project::execute(
                &store,
                &i,
                &c,
                "project_read",
                &json!({"path":path,"offset":offset}),
                false,
                &root,
                false,
            )
            .unwrap();
        }
        let pages = files(&store, &c, &i, &root, false, &[missing(path)]);
        assert_eq!(pages.len(), 1);
        assert!(pages[0]["content"].as_str().unwrap().contains("tail"));
        assert!(pages[0]["next_offset"].is_null());
        assert!(files(&store, &c, &i, &root, false, &[missing(path)]).is_empty());
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inline_continuations_skip_pages_already_delivered() {
        let reply = attach(
            json!({"structuredContent":{}}),
            json!({"items":[
                {"path":"done","next_offset":2},
                {"path":"partial","next_offset":2},
                {"path":"done"},
                {"path":"partial","next_offset":3,"next_column":5}
            ]}),
        );
        assert_eq!(
            reply["structuredContent"]["inline_reads"]["next_reads"],
            json!([{"path":"partial","offset":3,"column":5}])
        );
        assert_eq!(
            reply["content"][0]["text"],
            reply["structuredContent"].to_string()
        );
    }

    /// Owner stores 2026-11 (365 `review_file_coverage_required` refusals): a refusal
    /// now delivers the current pages of the missing changed files, recorded as a
    /// read on the reviewer's channel, so the same review passes the next time. A file
    /// outside the read scope or a protected path is never delivered, and a file
    /// larger than one delivery is continued where the earlier one stopped.
    #[test]
    fn a_coverage_refusal_delivers_the_missing_files_as_a_recorded_read() {
        let (root, store, i, c) = reviewer();
        let small: String = (1..=300)
            .map(|n| format!("{n:>4} {}\n", "x".repeat(60)))
            .collect();
        let big: String = (1..=2500)
            .map(|n| format!("{n:>4} {}\n", "y".repeat(60)))
            .collect();
        std::fs::write(root.join("small.rs"), &small).unwrap();
        std::fs::write(root.join("big.rs"), &big).unwrap();
        std::fs::write(root.join("secret.rs"), "secret\n").unwrap();
        std::fs::write(root.join(".env"), "TOKEN=1\n").unwrap();
        let complete = |path: &str| {
            crate::native_project::read_state(&store, &i, &c, path, None)
                .unwrap()
                .is_some_and(|v| v["complete"] == true)
        };
        let items = vec![
            missing("small.rs"),
            missing(".env"),
            "secret.rs (outside reviewer read scope)".to_owned(),
            missing("big.rs"),
        ];
        let first = inline(
            &store,
            &c,
            &i,
            &root,
            false,
            "review_project_revision_changed",
            &items,
        )
        .expect("delivery");
        assert_eq!(first["delivered_as_read"], true);
        assert!(first["note"]
            .as_str()
            .unwrap()
            .contains("fresh request key"));
        let paths: Vec<&str> = first["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"small.rs") && paths.contains(&"big.rs"));
        assert!(!paths.contains(&".env") && !paths.contains(&"secret.rs"));
        let next = first["items"]
            .as_array()
            .unwrap()
            .iter()
            .rfind(|item| item["path"] == "big.rs")
            .expect("large file page");
        let attached = attach(json!({"structuredContent":{}}), first.clone());
        let offset = next["next_offset"].as_u64().expect("incomplete page");
        assert_eq!(
            attached["structuredContent"]["inline_reads"]["next_reads"],
            json!([{"path":"big.rs","offset":offset,"column":next["next_column"].as_u64().unwrap_or(1)}])
        );
        assert!(complete("small.rs"), "delivered file counts as read");
        assert!(!complete("big.rs"), "the budget stops a very large file");
        assert!(
            crate::native_project::read_state(&store, &i, &c, ".env", None)
                .unwrap()
                .is_none()
        );
        assert!(
            crate::native_project::read_state(&store, &i, &c, "secret.rs", None)
                .unwrap()
                .is_none()
        );
        // The next refusal continues after the lines already delivered.
        let second = inline(
            &store,
            &c,
            &i,
            &root,
            false,
            "review_file_coverage_required",
            &[missing("big.rs")],
        )
        .expect("continued delivery");
        assert_eq!(second["items"][0]["start_line"], offset);
        let mut guard = 0;
        while !complete("big.rs") && guard < 10 {
            inline(
                &store,
                &c,
                &i,
                &root,
                false,
                "review_file_coverage_required",
                &[missing("big.rs")],
            );
            guard += 1;
        }
        assert!(complete("big.rs"));
        // Other codes and non-review channels carry no delivery.
        assert!(inline(&store, &c, &i, &root, false, "open_failed_check", &items).is_none());
        let mut worker = i.clone();
        worker.stage = Some("execution".into());
        assert!(inline(
            &store,
            &c,
            &worker,
            &root,
            false,
            "review_file_coverage_required",
            &items
        )
        .is_none());
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// `review_predecessor_reports_required` (17 owner refusals): the required report
    /// is delivered through its last page as the same channel-bound receipt a
    /// `read_report` call leaves, so the unread-report check is satisfied.
    #[test]
    fn a_predecessor_refusal_delivers_the_report_through_its_final_page() {
        let (root, store, i, c) = reviewer();
        let publisher = Publisher::new(&store);
        let d = publisher
            .create_draft("t", "worker", "general", "k")
            .unwrap();
        publisher
            .write_draft(
                "t",
                "worker",
                &d.draft_id,
                &format!(
                    "Cortex draft ID: `{}`\n\n# Round\n\n{}\n",
                    d.draft_id,
                    "x".repeat(30000)
                ),
            )
            .unwrap();
        let id = publisher
            .publish(
                "t",
                "worker",
                &d.draft_id,
                "k",
                Publication {
                    title: "Round",
                    summary: "Round report",
                    author: "worker",
                    source_revision: 0,
                    artifacts: json!([]),
                },
            )
            .unwrap()
            .report_id;
        store.write(|db| {
            db.execute(
                "INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-backend-dev','w','[]','[\"**\"]','execution','completed','aw',?)",
                [json!({"report_ref":id}).to_string()],
            )?;
            db.execute("UPDATE runtime_nodes SET dependencies_json='[\"work\"]' WHERE assignment_ref='ar'", [])?;
            Ok(())
        }).unwrap();
        let args = json!({"report_id":id,"limit":4000});
        assert_eq!(
            crate::native_documents::execute_read(&store, &c, &i, "read_report", &args, true)
                .unwrap_err()
                .code(),
            "required_report_direct_read",
        );
        let first = crate::native_documents::execute(&store, &c, &i, "read_report", &args).unwrap();
        let delivery = inline(
            &store,
            &c,
            &i,
            &root,
            false,
            "review_predecessor_reports_required",
            &[id.clone()],
        )
        .expect("report delivery");
        let pages = delivery["items"].as_array().unwrap();
        assert!(pages.len() >= 2 && pages.last().unwrap()["next_cursor"].is_null());
        assert!(first["next_cursor"].is_string());
        assert!(
            crate::native_results::predecessor_reading(&store, &c, &i, &Value::Null)
                .unwrap()
                .0
                .is_empty()
        );
        let read: i64 = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='REPORT_PAGE_READ'
                     AND json_extract(payload_json,'$.report_id')=? AND json_type(payload_json,'$.next_cursor')='null'",
                    [&id], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(read, 1);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
