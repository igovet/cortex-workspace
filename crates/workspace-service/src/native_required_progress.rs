//! What a worker still owes before `result_submit` is accepted, told on every read.
//! The read tools of an execution or review attempt (`project_read`, `read_report`,
//! `read_batch`) carry a `required_progress` object next to their own result: the
//! required changed files a review has read and has still to read, the required
//! predecessor reports a review has not finished, and the required reports an
//! execution worker has not finished. The counters are the same facts the refusals
//! `review_file_coverage_required`, `review_predecessor_reports_required` and
//! `required_reports_unread` are made of, so a model sees them before it submits.
//! Advisory and read-only: a failure to compute them never changes the reply.
use cortex_core::{
    channels::{Credential, Identity},
    lifecycle::completion,
    CoreResult, Store,
};
use serde_json::{json, Value};

const LISTED: usize = 3;

/// Tools whose replies carry the counters.
pub(crate) fn carries(name: &str) -> bool {
    matches!(name, "project_read" | "read_report" | "read_batch")
}

/// The progress of the attempt's required reading, or `None` when it owes none.
pub(crate) fn compute(
    store: &Store,
    credential: &Credential,
    i: &Identity,
) -> CoreResult<Option<Value>> {
    let Some(assignment) = i.assignment.as_deref() else {
        return Ok(None);
    };
    if i.role != "worker" {
        return Ok(None);
    }
    let mut progress = serde_json::Map::new();
    match i.stage.as_deref() {
        Some("review") => {
            if let Some(files) =
                store.read(|db| completion::review_coverage_progress_tx(db, &i.task, assignment))?
            {
                progress.insert("review_files".into(), files);
            }
            let (unread, _) =
                crate::native_results::predecessor_reading(store, credential, i, &json!({}))?;
            if !unread.is_empty() {
                progress.insert(
                    "predecessor_reports".into(),
                    json!({"unread":unread.len(),"next":unread.iter().take(LISTED).map(|r| json!({
                        "report_id":r["report_id"],"next_cursor":r["next_cursor"]})).collect::<Vec<_>>()}),
                );
            }
        }
        Some("execution") => {
            let required = store.read(|db| {
                cortex_core::required_reports::for_assignment(db, &i.task, assignment)
            })?;
            if !required.is_empty() {
                let unread = store.read(|db| {
                    crate::native_results::required_report_preflight(
                        store,
                        db,
                        &credential.channel_id,
                        i,
                    )
                })?;
                progress.insert(
                    "required_reports".into(),
                    json!({"required":required.len(),"unread":unread.len(),
                        "next":unread.iter().take(LISTED).map(|r| json!({
                            "report_id":r["report_id"],"next_cursor":r["next_cursor"],
                            "missing_characters":r["missing_characters"]})).collect::<Vec<_>>()}),
                );
            }
        }
        _ => {}
    }
    if progress.is_empty() {
        return Ok(None);
    }
    progress.insert(
        "note".into(),
        json!("What result_submit still requires to read; zero unread means this part is met. result_submit with check_only true reports every refusal without submitting."),
    );
    Ok(Some(Value::Object(progress)))
}

/// Put `progress` into a successful tool reply, in its structured content and in its
/// text when that text is the same JSON object.
pub(crate) fn attach(reply: &mut Value, progress: Value) {
    if reply["isError"] == true || !reply["structuredContent"].is_object() {
        return;
    }
    reply["structuredContent"]["required_progress"] = progress.clone();
    let text = reply["content"][0]["text"].as_str().map(str::to_owned);
    match text.as_deref().map(serde_json::from_str::<Value>) {
        Some(Ok(mut body)) if body.is_object() => {
            body["required_progress"] = progress;
            reply["content"][0]["text"] = json!(body.to_string());
        }
        _ => {
            if let Some(content) = reply["content"].as_array_mut() {
                content
                    .push(json!({"type":"text","text":format!("required_progress: {progress}")}));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_joins_a_json_reply_and_a_plain_text_reply_and_skips_errors() {
        let progress = json!({"review_files":{"required_files":3,"read":1,"unread":2}});
        let mut json_reply = json!({"content":[{"type":"text","text":"{\"path\":\"a\"}"}],
            "structuredContent":{"path":"a"},"isError":false});
        attach(&mut json_reply, progress.clone());
        assert_eq!(
            json_reply["structuredContent"]["required_progress"],
            progress
        );
        let body: Value =
            serde_json::from_str(json_reply["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["required_progress"], progress);
        assert_eq!(body["path"], "a");

        let mut plain = json!({"content":[{"type":"text","text":"file body"}],
            "structuredContent":{"path":"a"},"isError":false});
        attach(&mut plain, progress.clone());
        assert_eq!(plain["content"][0]["text"], "file body");
        assert!(plain["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("unread"));

        let mut refused = json!({"content":[],"structuredContent":{"code":"x"},"isError":true});
        let before = refused.clone();
        attach(&mut refused, progress);
        assert_eq!(refused, before);
        assert!(carries("project_read") && carries("read_batch") && !carries("result_submit"));
    }
}
