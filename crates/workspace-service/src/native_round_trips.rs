//! Fewer model round trips for a worker or coordinator channel.
//!
//! The runtime sees every direct `tools/call` of a channel. Two things it can do
//! without any model cooperation:
//!
//! * **Unchanged repeats.** A `read_report` page that this attempt and context stretch
//!   already received (same report, same characters, same SHA-256), and a read-only
//!   command whose output equals the output the same command returned earlier, are
//!   answered with a short notice instead of the content. The call still runs, succeeds
//!   and is recorded; only the reply body is shortened, so a changed report edition or a
//!   changed checkout (different output) is always served in full.
//! * **Batching hints.** After [`READ_RUN`] consecutive single reads, or [`COMMAND_RUN`]
//!   consecutive single commands, in one turn the next result carries one short tip
//!   naming `read_batch` or `sh -c`. Each kind is hinted at most once per channel.
//!
//! The memory is per channel (one attempt) and keyed by the context epoch, so a new
//! engine session or a compaction, which may have dropped what the model was shown,
//! returns content in full again.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;

/// Consecutive direct reads in one turn before the `read_batch` tip.
pub(crate) const READ_RUN: usize = 4;
/// Consecutive direct commands in one turn before the `sh -c` tip.
pub(crate) const COMMAND_RUN: usize = 3;
/// A repeat shorter than this is not worth replacing.
const MIN_REPLACED: usize = 300;
/// Entries kept per memory before it starts again.
const MEMORY: usize = 512;

pub(crate) const READ_TIP: &str =
    "Use read_batch for up to 8 independent reads of files or optional reports. Read required reports and sections directly with read_report, including continuation pages.";
const REUSE_TIP: &str =
    "Keep earlier reads in order and reuse them while current. Finish required pages and reread when the task requires it, a file may have changed or context is missing.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    Command,
}

#[derive(Default)]
struct State {
    kind: Option<Kind>,
    run: usize,
    hinted_read: bool,
    hinted_reuse: bool,
    hinted_command: bool,
    reports: HashMap<String, String>,
    commands: HashMap<String, (String, String)>,
}

#[derive(Default)]
pub(crate) struct RoundTrips {
    state: Mutex<State>,
}

fn kind(name: &str) -> Option<Kind> {
    match name {
        // A report may require direct delivery, including every continuation page.
        // The reply here carries no receipt indicating whether it was required.
        "project_read" | "list_reports" | "list_sources" | "read_source" | "read_draft"
        | "read_skill" => Some(Kind::Read),
        "command_run" | "outside_command" => Some(Kind::Command),
        _ => None,
    }
}

fn command_tip(name: &str) -> String {
    format!("Tip: combine these checks into one {name} with sh -c '…; …' (one call, one combined output, one round trip).")
}

/// Whether an argv only inspects: its output depends on files, and running it again
/// changes nothing. Conservative: anything unrecognised is not read-only.
pub(crate) fn read_only(argv: &[String]) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    let base = std::path::Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    match base {
        "sh" | "bash" => {
            let [_, flag, script] = argv else {
                return false;
            };
            if flag != "-c" && flag != "-lc" {
                return false;
            }
            read_only_script(script)
        }
        _ => read_only_simple(base, &argv[1..]),
    }
}

fn read_only_simple(program: &str, args: &[String]) -> bool {
    if args.iter().any(|a| a.starts_with("--output")) {
        return false;
    }
    match program {
        "ls" | "cat" | "head" | "tail" | "wc" | "stat" | "pwd" | "grep" | "rg" | "sha256sum"
        | "md5sum" | "file" | "du" | "tree" | "which" => true,
        "git" => {
            let mut rest = args.iter().peekable();
            while let Some(arg) = rest.peek() {
                match arg.as_str() {
                    "-C" | "-c" => {
                        rest.next();
                        rest.next();
                    }
                    "--no-pager" | "--no-optional-locks" | "-P" => {
                        rest.next();
                    }
                    _ => break,
                }
            }
            matches!(
                rest.next().map(String::as_str),
                Some(
                    "status"
                        | "log"
                        | "diff"
                        | "show"
                        | "rev-parse"
                        | "ls-files"
                        | "ls-tree"
                        | "cat-file"
                        | "rev-list"
                        | "blame"
                        | "describe"
                        | "shortlog"
                        | "name-rev"
                )
            )
        }
        _ => false,
    }
}

fn read_only_script(script: &str) -> bool {
    let cleaned = script.replace("&&", ";").replace("||", ";");
    if cleaned.contains(['&', '>', '`', '<', '\\']) || cleaned.contains("$(") {
        return false;
    }
    let mut any = false;
    for segment in cleaned.split([';', '|', '\n']) {
        let words: Vec<String> = segment
            .split_whitespace()
            .map(|w| w.trim_matches(['\'', '"']).to_owned())
            .collect();
        if words.is_empty() {
            continue;
        }
        any = true;
        if !read_only_simple(
            std::path::Path::new(&words[0])
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(""),
            &words[1..],
        ) {
            return false;
        }
    }
    any
}

fn sha(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

impl RoundTrips {
    /// A new prompt starts a new turn: the consecutive-call run starts again. The hints
    /// already given stay given for the attempt.
    pub(crate) fn begin_turn(&self) {
        let mut state = self.state.lock().unwrap();
        state.kind = None;
        state.run = 0;
    }

    /// Whether answering this call needs the context epoch (an unchanged-repeat check).
    pub(crate) fn wants_epoch(name: &str, arguments: &Value) -> bool {
        match name {
            "read_report" => true,
            "command_run" | "outside_command" => argv_of(arguments).is_some_and(|a| read_only(&a)),
            _ => false,
        }
    }

    /// Shorten an unchanged repeat and add the batching tip to one successful reply.
    /// `epoch` is the model's current context stretch, `None` when it could not be read
    /// (nothing is then shortened).
    pub(crate) fn annotate(
        &self,
        name: &str,
        arguments: &Value,
        reply: &mut Value,
        epoch: Option<&str>,
        now: &str,
    ) {
        if reply["isError"] == true {
            return;
        }
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        if let Some(epoch) = epoch {
            match name {
                "read_report" => Self::repeat_report(state, reply, epoch, now),
                "command_run" | "outside_command" => {
                    Self::repeat_command(state, name, arguments, reply, epoch, now)
                }
                _ => {}
            }
        }
        if name == "read_batch" {
            state.hinted_read = true;
        }
        // A continuation depends on its preceding page. An unchanged page
        // already has a receipt. Neither is evidence of independent work to
        // batch. Only suggest reuse for a complete, single-page repeat.
        if name == "project_read" {
            let page = &reply["structuredContent"];
            let continuation = arguments["offset"].as_u64().unwrap_or(1) > 1
                || arguments["column"].as_u64().unwrap_or(1) > 1
                || page["start_column"].as_u64().unwrap_or(1) > 1;
            if continuation || page["unchanged"] == true {
                state.kind = None;
                state.run = 0;
                if !continuation
                    && !state.hinted_reuse
                    && page["start_line"] == 1
                    && page["start_column"] == 1
                    && page["next_offset"].is_null()
                    && page["next_column"].is_null()
                    && page["read_coverage_complete"] == true
                    && page["full_content_sha256"].is_string()
                    && page["full_content_sha256"] == page["sha256"]
                {
                    if let Some(content) = reply["content"].as_array_mut() {
                        content.push(json!({"type":"text","text":REUSE_TIP}));
                        state.hinted_reuse = true;
                    }
                }
                return;
            }
        }
        match kind(name) {
            None => {
                state.kind = None;
                state.run = 0;
            }
            Some(k) => {
                if state.kind == Some(k) {
                    state.run += 1;
                } else {
                    state.kind = Some(k);
                    state.run = 1;
                }
                let (limit, hinted) = match k {
                    Kind::Read => (READ_RUN, &mut state.hinted_read),
                    Kind::Command => (COMMAND_RUN, &mut state.hinted_command),
                };
                if state.run >= limit && !*hinted {
                    *hinted = true;
                    let tip = match k {
                        Kind::Read => READ_TIP.to_owned(),
                        Kind::Command => command_tip(name),
                    };
                    if let Some(content) = reply["content"].as_array_mut() {
                        content.push(json!({"type":"text","text":tip}));
                    }
                }
            }
        }
    }

    fn repeat_report(state: &mut State, reply: &mut Value, epoch: &str, now: &str) {
        let value = &reply["structuredContent"];
        let (Some(id), Some(digest), Some(start), Some(end), Some(markdown)) = (
            value["report_id"].as_str(),
            value["sha256"].as_str(),
            value["start_character"].as_u64(),
            value["end_character"].as_u64(),
            value["markdown"].as_str(),
        ) else {
            return;
        };
        let key = format!("{epoch}|{id}|{digest}|{start}|{end}");
        if let Some(at) = state.reports.get(&key) {
            if markdown.chars().count() >= MIN_REPLACED {
                let notice = format!("[Already read in this attempt at {at}, unchanged: report {id}, characters {start} to {end}, same SHA-256. See your earlier result; continue with next_cursor if it is not null.]");
                let mut value = value.clone();
                value["markdown"] = json!(notice);
                *reply = crate::native_sources::reply(value);
            }
            return;
        }
        if state.reports.len() >= MEMORY {
            state.reports.clear();
        }
        state.reports.insert(key, now.to_owned());
    }

    fn repeat_command(
        state: &mut State,
        name: &str,
        arguments: &Value,
        reply: &mut Value,
        epoch: &str,
        now: &str,
    ) {
        let Some(argv) = argv_of(arguments).filter(|a| read_only(a)) else {
            return;
        };
        let value = &reply["structuredContent"];
        let (true, Some(output), Some(_)) = (
            value["complete"] == true,
            value["output"].as_str(),
            value["exit_code"].as_i64(),
        ) else {
            return;
        };
        let key = format!(
            "{epoch}|{name}|{}|{}",
            json!(argv),
            arguments["cwd"].as_str().unwrap_or("")
        );
        let digest = sha(output);
        match state.commands.get(&key) {
            Some((prior, at)) if *prior == digest => {
                if output.len() >= MIN_REPLACED {
                    let mut value = value.clone();
                    value["output"] = json!(format!("[Same output as your earlier identical run at {at}; unchanged, see your earlier result. exit_code and tool_call_ref are for this run, and the complete output is retained under large_output_id.]"));
                    value["output_unchanged_since"] = json!(at);
                    *reply = crate::native_sources::reply(value);
                }
            }
            _ => {
                if state.commands.len() >= MEMORY {
                    state.commands.clear();
                }
                state.commands.insert(key, (digest, now.to_owned()));
            }
        }
    }
}

fn argv_of(arguments: &Value) -> Option<Vec<String>> {
    arguments["argv"]
        .as_array()?
        .iter()
        .map(|a| a.as_str().map(str::to_owned))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(markdown: &str, digest: &str) -> Value {
        crate::native_sources::reply(json!({"report_id":"r_aaaaaaaaaaaa","sha256":digest,
            "start_character":0,"end_character":markdown.len(),"next_cursor":null,"markdown":markdown}))
    }
    fn command(output: &str) -> Value {
        crate::native_sources::reply(
            json!({"argv":["git","status"],"complete":true,"exit_code":0,
            "output":output,"tool_call_ref":"c1","large_output_id":"lo_1"}),
        )
    }
    fn text(reply: &Value) -> &str {
        reply["structuredContent"]["markdown"].as_str().unwrap()
    }
    fn tips(reply: &Value) -> usize {
        reply["content"].as_array().unwrap().len() - 1
    }

    #[test]
    fn an_unchanged_report_page_is_short_and_a_changed_edition_is_full() {
        let rt = RoundTrips::default();
        let body = "x".repeat(2000);
        let args = json!({"report_id":"r_aaaaaaaaaaaa"});
        let mut first = report(&body, "d1");
        rt.annotate("read_report", &args, &mut first, Some("e#0"), "T1");
        assert_eq!(text(&first), body);
        let mut again = report(&body, "d1");
        rt.annotate("read_report", &args, &mut again, Some("e#0"), "T2");
        assert!(text(&again).contains("Already read in this attempt at T1"));
        assert!(text(&again).len() < 400);
        assert_eq!(again["isError"], false);
        let mut changed = report(&body, "d2");
        rt.annotate("read_report", &args, &mut changed, Some("e#0"), "T3");
        assert_eq!(text(&changed), body);
        // A compaction or new session is a new epoch: served in full again.
        let mut next = report(&body, "d1");
        rt.annotate("read_report", &args, &mut next, Some("e#1"), "T4");
        assert_eq!(text(&next), body);
    }

    #[test]
    fn a_repeated_read_only_command_is_short_until_its_output_changes() {
        let rt = RoundTrips::default();
        let args = json!({"argv":["git","status","--short"],"request_key":"k"});
        let out = "M file.rs\n".repeat(60);
        let mut first = command(&out);
        rt.annotate("command_run", &args, &mut first, Some("e#0"), "T1");
        assert_eq!(first["structuredContent"]["output"], out);
        let mut same = command(&out);
        rt.annotate("command_run", &args, &mut same, Some("e#0"), "T2");
        assert!(same["structuredContent"]["output"]
            .as_str()
            .unwrap()
            .contains("T1"));
        assert_eq!(same["structuredContent"]["exit_code"], 0);
        assert_eq!(same["structuredContent"]["tool_call_ref"], "c1");
        // The checkout changed: the output differs and is served in full.
        let changed = format!("{out}?? new.rs\n");
        let mut after = command(&changed);
        rt.annotate("command_run", &args, &mut after, Some("e#0"), "T3");
        assert_eq!(after["structuredContent"]["output"], changed);
        // A command that is not read-only is never shortened.
        let build = json!({"argv":["cargo","test"],"request_key":"k"});
        for at in ["T4", "T5"] {
            let mut r = command(&out);
            rt.annotate("command_run", &build, &mut r, Some("e#0"), at);
            assert_eq!(r["structuredContent"]["output"], out);
        }
    }

    #[test]
    fn read_only_classification_is_conservative() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(read_only(&v(&["git", "-C", "x", "status"])));
        assert!(read_only(&v(&["ls", "-la"])));
        assert!(read_only(&v(&[
            "sh",
            "-c",
            "git status --short; git log --oneline -5 && ls src | head"
        ])));
        assert!(!read_only(&v(&["git", "commit", "-m", "x"])));
        assert!(!read_only(&v(&["git", "diff", "--output=f"])));
        assert!(!read_only(&v(&["sh", "-c", "git status > out"])));
        assert!(!read_only(&v(&["sh", "-c", "ls; rm -rf x"])));
        assert!(!read_only(&v(&["sh", "-c", "ls $(rm x)"])));
        assert!(!read_only(&v(&["cargo", "test"])));
    }

    #[test]
    fn report_pages_never_trigger_a_batching_tip() {
        let rt = RoundTrips::default();
        for page in 0..=READ_RUN {
            let mut reply = report("text", "digest");
            let args = json!({"report_id":"r_aaaaaaaaaaaa","cursor":format!("page-{page}")});
            rt.annotate("read_report", &args, &mut reply, None, "T");
            assert_eq!(tips(&reply), 0);
        }
        assert!(READ_TIP.contains("optional reports"));
        assert!(READ_TIP.contains("continuation pages"));
    }

    #[test]
    fn completed_repeats_get_one_reuse_tip_and_continuations_never_suggest_batching() {
        let rt = RoundTrips::default();
        let whole = json!({"unchanged":true,"start_line":1,"start_column":1,"next_offset":null,"next_column":null,
            "read_coverage_complete":true,"full_content_sha256":"same","sha256":"same"});
        let mut partial = whole.clone();
        partial["next_column"] = json!(2001);
        partial["next_offset"] = json!(1);
        for n in 0..=READ_RUN {
            for (args, page) in [
                (json!({"path":"a"}), partial.clone()),
                (json!({"path":"a","offset":1,"column":2001}), whole.clone()),
                (json!({"path":"a","offset":2}), json!({"content":"line 2"})),
                (
                    json!({"path":"a"}),
                    json!({"content":"changed","sha256":"new"}),
                ),
            ] {
                let mut reply = crate::native_sources::reply(page.clone());
                rt.annotate("project_read", &args, &mut reply, None, "T");
                assert_eq!(tips(&reply), 0, "round {n}");
                assert_eq!(reply["structuredContent"], page);
            }
        }
        for n in 0..=READ_RUN {
            let mut reply = crate::native_sources::reply(whole.clone());
            rt.annotate("project_read", &json!({"path":"a"}), &mut reply, None, "T");
            assert_eq!(reply["structuredContent"], whole);
            assert_eq!(tips(&reply), usize::from(n == 0));
            if n == 0 {
                assert_eq!(reply["content"][1]["text"], REUSE_TIP);
            }
        }
    }

    #[test]
    fn the_batching_tip_comes_once_after_consecutive_singles() {
        let rt = RoundTrips::default();
        let args = json!({"path":"a"});
        for n in 1..=5 {
            let mut reply = crate::native_sources::reply(json!({"content":"c"}));
            rt.annotate("project_read", &args, &mut reply, None, "T");
            let expected = usize::from(n == READ_RUN);
            assert_eq!(tips(&reply), expected, "call {n}");
            if n == READ_RUN {
                assert_eq!(reply["content"][1]["text"], READ_TIP);
            }
        }
        // Another kind of call restarts the run; the tip is not repeated for reads.
        let mut other = crate::native_sources::reply(json!({}));
        rt.annotate("result_submit", &json!({}), &mut other, None, "T");
        for _ in 0..8 {
            let mut reply = crate::native_sources::reply(json!({"content":"c"}));
            rt.annotate("project_read", &args, &mut reply, None, "T");
            assert_eq!(tips(&reply), 0);
        }
        // Commands have their own tip, once.
        let cmd = json!({"argv":["cargo","build"]});
        let mut seen = 0;
        for _ in 0..6 {
            let mut reply = command("ok");
            rt.annotate("command_run", &cmd, &mut reply, None, "T");
            seen += tips(&reply);
            if tips(&reply) == 1 {
                assert!(reply["content"][1]["text"]
                    .as_str()
                    .unwrap()
                    .contains("sh -c"));
            }
        }
        assert_eq!(seen, 1);
    }

    #[test]
    fn using_read_batch_silences_the_read_tip() {
        let rt = RoundTrips::default();
        let mut batch = crate::native_sources::reply(json!({}));
        rt.annotate("read_batch", &json!({}), &mut batch, None, "T");
        for _ in 0..6 {
            let mut reply = crate::native_sources::reply(json!({}));
            rt.annotate("project_read", &json!({"path":"a"}), &mut reply, None, "T");
            assert_eq!(tips(&reply), 0);
        }
    }
}
