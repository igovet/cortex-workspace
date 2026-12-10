//! The owner can retire an owed verification command by telling the runtime, in a
//! chat message, to remove or stop using the path the command runs.
//!
//! Owed commands (`plan::required_verification`) are runtime-owned, so a model cannot
//! waive them. The owner can: a `USER_STEERING` message (the owner's own text, recorded
//! by the runtime; a model cannot write one) that names a path argument of an owed
//! command, on token boundaries, together with a removal or replacement intent
//! retires that command. Nothing else does: a message without the intent, a path the
//! message does not name, and peer checks are untouched. The newest message that
//! mentions a path decides, so a later "use it again" restores the obligation.
use super::event_tx;
use crate::CoreResult;
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};

/// Recorded once per retired command and owner message.
pub const RETIRED_BY_OWNER: &str = "PLAN_VERIFICATION_RETIRED_BY_OWNER";

/// Phrases (lowercase) that turn a message into a removal, refusal or substitution
/// of what it names.
const INTENT: &[&str] = &[
    "удали",
    "удалить",
    "убери",
    "убрать",
    "выкини",
    "сотри",
    "не используй",
    "не использовать",
    "не надо использовать",
    "не нужен",
    "не нужна",
    "не нужно",
    "только те",
    "только тесты проекта",
    "только проектные",
    "заложены в проект",
    "remove",
    "delete",
    "drop ",
    "get rid of",
    "don't use",
    "do not use",
    "dont use",
    "stop using",
    "no longer use",
    "only the project",
    "only use the project",
    "project's own",
    "only those in the project",
];
/// Phrases that negate an intent word they contain; they are removed before matching.
const NEGATED: &[&str] = &[
    "не удаляй",
    "не удалять",
    "не убирай",
    "не убирать",
    "не стирай",
    "don't delete",
    "do not delete",
    "don't remove",
    "do not remove",
    "never delete",
    "never remove",
    "dont delete",
    "dont remove",
];

/// One owed command the owner retired.
#[derive(Clone, Debug, PartialEq)]
pub struct Retired {
    pub argv: Value,
    pub token: String,
    pub owner_event: i64,
}

pub(super) fn has_intent(text: &str) -> bool {
    let mut lower = text.to_lowercase().replace('’', "'");
    for phrase in NEGATED {
        lower = lower.replace(phrase, " ");
    }
    INTENT.iter().any(|word| lower.contains(word))
}

fn path_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+' | '~')))
        .map(|t| t.trim_matches(|c| matches!(c, '.' | '-' | '/')))
        .map(|t| t.strip_prefix("./").unwrap_or(t))
        .filter(|t| t.len() >= 3 && (t.contains('/') || !GENERIC.contains(&t.to_lowercase().as_str())))
        .map(str::to_owned)
        .collect()
}

/// Bare words that name a whole class of paths; alone they never retire a command.
const GENERIC: &[&str] = &[
    "test", "tests", "src", "scripts", "script", "bin", "lib", "build", "check", "checks",
    "run", "docs", "doc", "packages", "crates", "spec", "specs", "tmp", "temp", "the", "and",
    "sh", "cargo", "npm", "node", "make", "all", "any", "not", "use",
];

fn names(arg: &str, token: &str) -> bool {
    let arg = arg.strip_prefix("./").unwrap_or(arg);
    if !token.contains('/') {
        // A bare name matches the leading directory or the file name of the argument.
        let mut parts = arg.split('/');
        let first = parts.next();
        let last = arg.rsplit('/').next();
        return first == Some(token) && arg.contains('/') || last == Some(token);
    }
    arg == token
        || arg
            .strip_prefix(token)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The owner messages of the task since it was last created or reopened, oldest first.
fn owner_messages(db: &Connection, task: &str) -> CoreResult<Vec<(i64, String)>> {
    let mut stmt = db.prepare(
        "SELECT id,json_extract(payload_json,'$.text') FROM runtime_events
         WHERE task_id=?1 AND type='USER_STEERING' AND actor='runtime'
           AND json_type(payload_json,'$.text')='text'
           AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
               AND type IN ('TASK_CREATED','TASK_REOPENED')),0)
         ORDER BY id",
    )?;
    let rows = stmt
        .query_map([task], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The commands of `owed` the owner retired, each with the matched token and message.
pub(super) fn retired_among(
    db: &Connection,
    task: &str,
    owed: &[Value],
) -> CoreResult<Vec<Retired>> {
    if owed.is_empty() {
        return Ok(Vec::new());
    }
    let messages: Vec<(i64, String, Vec<String>)> = owner_messages(db, task)?
        .into_iter()
        .map(|(id, text)| {
            let tokens = path_tokens(&text);
            (id, text, tokens)
        })
        .collect();
    let mut out = Vec::new();
    for argv in owed {
        let args: Vec<&str> = argv
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|a| !a.starts_with('-') && a.contains('/') && !a.starts_with('/'))
            .collect();
        'argv: for (id, text, tokens) in messages.iter().rev() {
            for token in tokens {
                if args.iter().any(|a| names(a, token)) {
                    // The newest message that names the path decides.
                    if has_intent(text) {
                        out.push(Retired {
                            argv: argv.clone(),
                            token: token.clone(),
                            owner_event: *id,
                        });
                    }
                    break 'argv;
                }
            }
        }
    }
    Ok(out)
}

/// Record each retirement once (same command and owner message).
pub(super) fn record_tx(
    db: &Transaction<'_>,
    task: &str,
    retired: &[Retired],
    reason: &str,
) -> CoreResult<()> {
    for r in retired {
        let known: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=?
               AND json_extract(payload_json,'$.owner_event')=? AND json_extract(payload_json,'$.argv')=json(?))",
            (task, RETIRED_BY_OWNER, r.owner_event, r.argv.to_string()),
            |row| row.get(0),
        )?;
        if !known {
            event_tx(
                db,
                task,
                RETIRED_BY_OWNER,
                json!({"argv":r.argv,"matched_token":r.token,"owner_event":r.owner_event,"reason":reason}),
            )?;
        }
    }
    Ok(())
}

/// Before verification runs: drop the commands the owner retired from the plan in
/// force, so a command whose path the owner had removed is never scheduled. Only
/// commands that were owed (kept or carried by the runtime) are dropped, and at
/// least one command always remains.
pub fn retire_tx(db: &Transaction<'_>, task: &str) -> CoreResult<Vec<Value>> {
    let Some(mut plan) = super::plan::plan_in_force(db, task)? else {
        return Ok(Vec::new());
    };
    let commands = plan["verification"].as_array().cloned().unwrap_or_default();
    let (_, retired) = super::plan::required_verification_split(db, task)?;
    let drop: Vec<&Retired> = retired
        .iter()
        .filter(|r| commands.contains(&r.argv))
        .collect();
    if drop.is_empty() || drop.len() >= commands.len() {
        return Ok(Vec::new());
    }
    let kept: Vec<Value> = commands
        .iter()
        .filter(|c| !drop.iter().any(|r| r.argv == **c))
        .cloned()
        .collect();
    plan["verification"] = json!(kept);
    super::scope_reduction::prune_bindings(&mut plan);
    db.execute(
        "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
        (plan.to_string(), task),
    )?;
    let superseded: Vec<Value> = drop
        .iter()
        .map(|r| json!({"argv":r.argv,"reason":"owner_removed_path"}))
        .collect();
    let owned: Vec<Retired> = drop.into_iter().cloned().collect();
    record_tx(db, task, &owned, "unscheduled")?;
    event_tx(
        db,
        task,
        "VERIFICATION_REVISED",
        json!({"verification":kept,"dropped_failed":[],"superseded":superseded}),
    )?;
    Ok(superseded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(text: &str, arg: &str) -> bool {
        path_tokens(text).iter().any(|t| names(arg, t))
    }

    #[test]
    fn bare_directory_name_matches_leading_component() {
        assert!(hit("Удали tmp-gate и тесты", "tmp-gate/check.sh"));
        assert!(hit("remove ./tmp-gate", "tmp-gate/check.sh"));
        assert!(hit("delete check.sh", "tmp-gate/check.sh"));
        assert!(!hit("remove tmp-gat", "tmp-gate/check.sh"));
        assert!(!hit("remove gate", "tmp-gate/check.sh"));
    }

    #[test]
    fn generic_words_alone_retire_nothing() {
        assert!(!hit("remove the tests", "scripts/test.sh"));
        assert!(!hit("remove scripts", "scripts/test.sh"));
        assert!(!hit("delete src and tests", "tests/run.sh"));
        assert!(!hit("rm ab", "ab/x.sh"));
    }
}
