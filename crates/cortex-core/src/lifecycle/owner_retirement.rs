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

// Complete imperative prefixes only. Verbs inside paths, descriptions or
// negated instructions cannot supply intent for a different object.
const REMOVE: &[&str] = &[
    "удали ",
    "удалить ",
    "убери ",
    "убрать ",
    "выкини ",
    "сотри ",
    "не используй ",
    "не использовать ",
    "не надо использовать ",
    "не нужен ",
    "не нужна ",
    "не нужно ",
    "remove ",
    "delete ",
    "drop ",
    "get rid of ",
    "don't use ",
    "do not use ",
    "dont use ",
    "stop using ",
    "no longer use ",
];

/// One owed command the owner retired.
#[derive(Clone, Debug, PartialEq)]
pub struct Retired {
    pub argv: Value,
    pub token: String,
    pub owner_event: i64,
}

fn path_token(word: &str) -> Option<&str> {
    let path = word
        .strip_prefix("./")
        .unwrap_or(word)
        .trim_end_matches('/');
    (path.len() >= 3
        && !path.starts_with(['-', '/'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && (path.contains('/') || !GENERIC.contains(&path.to_lowercase().as_str())))
    .then_some(path)
}

fn path_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+' | '~')))
        .filter_map(|word| path_token(word.trim_end_matches('.')))
        .map(str::to_owned)
        .collect()
}

fn object(text: &str) -> &str {
    [('"', '"'), ('\'', '\''), ('«', '»'), ('“', '”'), ('`', '`')]
        .into_iter()
        .find_map(|(a, b)| text.strip_prefix(a)?.strip_suffix(b))
        .unwrap_or(text)
}

// A quoted argument is allowed. A quoted instruction, example or conditional
// is never an instruction, even when it contains a comma or a line break.
fn uncertain(text: &str) -> bool {
    text.contains(['?', '？'])
        || text.contains("```")
        || text.split_whitespace().any(|word| {
            let word = word.trim_matches([',', ';', ':', '.', '!']);
            (word.starts_with(['"', '\'', '«', '“', '‘', '`']) && object(word) == word)
                || matches!(
                    word.to_lowercase().as_str(),
                    "if" | "unless"
                        | "whether"
                        | "maybe"
                        | "perhaps"
                        | "example"
                        | "or"
                        | "when"
                        | "suppose"
                        | "hypothetically"
                        | "assuming"
                        | "если"
                        | "ли"
                        | "возможно"
                        | "например"
                        | "или"
                        | "бы"
                        | "когда"
                        | "допустим"
                        | "предположим"
                        | "пример"
                )
        })
}

fn strip_phrase<'a>(text: &'a str, phrases: &[&str]) -> Option<&'a str> {
    let lower = text.to_lowercase();
    phrases.iter().find_map(|phrase| {
        lower.strip_prefix(phrase)?;
        text.get(phrase.len()..)
    })
}

/// Only direct objects of affirmative imperatives are eligible. An explicit
/// verb on the other side of a conjunction starts its own instruction.
pub(super) fn removal_targets(text: &str) -> Vec<String> {
    let text = text.replace('’', "'");
    if uncertain(&text) {
        return Vec::new();
    }
    let mut targets = Vec::new();
    let mut antecedent = None;
    let mut list = false;
    let mut clause = Vec::new();
    let mut finish = |words: &mut Vec<&str>, conjunction: bool| {
        let joined = words.join(" ");
        words.clear();
        let body = strip_phrase(&joined, &["please ", "пожалуйста "]).unwrap_or(&joined);
        let mut target = strip_phrase(body, REMOVE);
        if target.is_none() {
            let lower = body.to_lowercase();
            if let Some((_, name)) = lower
                .split_once(" instead of ")
                .filter(|(what, _)| {
                    matches!(
                        *what,
                        "only the project's tests"
                            | "only use the project's tests"
                            | "only those in the project"
                            | "use only the project's tests"
                    )
                })
                .or_else(|| {
                    lower.split_once(" вместо ").filter(|(what, _)| {
                        matches!(
                            *what,
                            "только тесты проекта"
                                | "только проектные"
                                | "только те что в проекте"
                                | "только те что заложены в проект"
                        )
                    })
                })
            {
                target = body.get(body.len().saturating_sub(name.len())..);
            } else {
                target = [" не нужен", " не нужна", " не нужно"]
                    .into_iter()
                    .find_map(|suffix| body.strip_suffix(suffix));
            }
        }
        if target.is_none() && list && body.split_whitespace().count() == 1 {
            target = Some(body);
        }
        // In a direct question about one named path, "удали его" can
        // refer to that one path. Never guess between multiple antecedents.
        if let Some(about) =
            strip_phrase(body, &["а зачем ты используешь ", "зачем ты используешь "])
        {
            let mut paths = about.split_whitespace().filter(|w| w.contains('/'));
            antecedent = paths
                .next()
                .filter(|_| paths.next().is_none())
                .map(str::to_owned);
        }
        list = false;
        if let Some(raw) = target {
            let raw = raw.strip_suffix(" anymore").unwrap_or(raw);
            let name = object(raw);
            if matches!(name, "его" | "её" | "ее") {
                if let Some(path) = antecedent.take() {
                    targets.push(path);
                }
            } else if !name.is_empty() {
                targets.push(name.to_owned());
            }
            list = conjunction && !name.contains(' ');
        }
    };
    for word in text.split_whitespace() {
        let trimmed = word.trim_end_matches([',', ';', '!', '.']);
        let lower = trimmed.to_lowercase();
        if matches!(lower.as_str(), "and" | "и" | "but" | "но" | "а") {
            finish(&mut clause, matches!(lower.as_str(), "and" | "и"));
        } else if matches!(trimmed, "-" | "—")
            && strip_phrase(
                &clause.join(" "),
                &["а зачем ты используешь ", "зачем ты используешь "],
            )
            .is_some()
        {
            finish(&mut clause, false);
        } else {
            if !trimmed.is_empty() {
                clause.push(trimmed);
            }
            if trimmed != word {
                finish(&mut clause, false);
            }
        }
    }
    finish(&mut clause, false);
    targets
}

/// Bare words that name a whole class of paths; alone they never retire a command.
const GENERIC: &[&str] = &[
    "test", "tests", "src", "scripts", "script", "bin", "lib", "build", "check", "checks", "run",
    "docs", "doc", "packages", "crates", "spec", "specs", "tmp", "temp", "the", "and", "sh",
    "cargo", "npm", "node", "make", "all", "any", "not", "use",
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

/// Index the exact targets once for all owed commands. Competing mentions
/// of the same path in one message leave it owed.
struct Intent {
    tokens: std::collections::BTreeMap<String, usize>,
    targets: std::collections::BTreeSet<String>,
}

impl Intent {
    fn parse(text: &str) -> Self {
        let mut tokens = std::collections::BTreeMap::new();
        for token in path_tokens(text) {
            *tokens.entry(token).or_default() += 1;
        }
        let targets = removal_targets(text)
            .into_iter()
            .filter_map(|target| path_token(&target).map(str::to_owned))
            .collect();
        Self { tokens, targets }
    }

    fn has_intent_for(&self, token: &str) -> bool {
        self.tokens.get(token) == Some(&1) && self.targets.contains(token)
    }
}

fn arguments(argv: &Value) -> impl Iterator<Item = &str> {
    argv.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|a| !a.starts_with(['-', '/']))
        .map(|a| a.strip_prefix("./").unwrap_or(a))
        .filter(|a| a.contains('/') || a.contains('.'))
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
    let messages: Vec<_> = owner_messages(db, task)?
        .into_iter()
        .map(|(id, text)| (id, Intent::parse(&text)))
        .collect();
    let mut files = std::collections::BTreeMap::new();
    let mut directories = std::collections::BTreeSet::new();
    for arg in owed.iter().flat_map(arguments) {
        if let Some((directory, _)) = arg.split_once('/') {
            directories.insert(directory);
        }
        *files
            .entry(arg.rsplit('/').next().unwrap())
            .or_insert(0usize) += 1;
    }
    let mut out = Vec::new();
    for argv in owed {
        let args: Vec<_> = arguments(argv).collect();
        for (id, intent) in messages.iter().rev() {
            let mut mentioned = intent
                .tokens
                .keys()
                .filter(|token| args.iter().any(|arg| names(arg, token)));
            let Some(token) = mentioned.next() else {
                continue;
            };
            // Directories intentionally cover their descendants. A basename
            // that also names a directory or occurs twice is ambiguous.
            if std::iter::once(token).chain(mentioned).all(|name| {
                intent.has_intent_for(name)
                    && files
                        .get(name.as_str())
                        .is_none_or(|count| *count == 1 && !directories.contains(name.as_str()))
            }) {
                out.push(Retired {
                    argv: argv.clone(),
                    token: token.clone(),
                    owner_event: *id,
                });
            }
            break;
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

    #[test]
    fn a_filename_argument_can_be_named_without_a_directory() {
        assert!(hit("delete verify.sh", "verify.sh"));
    }

    #[test]
    fn negation_is_scoped_to_the_named_filename() {
        for text in [
            "do not delete keep.sh, remove drop.sh",
            "remove drop.sh and keep keep.sh",
            "не удаляй keep.sh, удали drop.sh",
            "убери drop.sh и сохрани keep.sh",
            "do not remove keep.sh but не используй drop.sh",
            "Не удаляй keep.sh, но remove drop.sh",
            "Удали drop.sh. Don't delete keep.sh.",
        ] {
            let intent = Intent::parse(text);
            assert!(!intent.has_intent_for("keep.sh"), "{text}");
            assert!(intent.has_intent_for("drop.sh"), "{text}");
        }
    }

    #[test]
    fn only_direct_removal_objects_are_eligible() {
        for text in [
            "Please run tests/delete.sh",
            "run tests/delete.sh and remove something",
            "Never drop tests/delete.sh",
            "don't stop using tests/delete.sh",
            "не надо удалять tests/delete.sh",
            "не удали tests/delete.sh",
            "Если сломается, delete tests/delete.sh",
            "delete tests/delete.sh if needed",
            "remove tests/delete.sh?",
            "Example, remove tests/delete.sh",
            "He said «please, remove tests/delete.sh»",
            "`remove tests/delete.sh`",
            "удали tests/delete.sh и оставь tests/delete.sh",
            "remove tests/delete.sh.bak and keep tests/delete.sh",
            "remove ../tests/delete.sh",
            "remove /tests/delete.sh",
            "remove tests/Delete.sh and keep tests/delete.sh",
        ] {
            assert!(
                !Intent::parse(text).has_intent_for("tests/delete.sh"),
                "{text}"
            );
        }
        for text in [
            "Please remove ./tests/delete.sh",
            "Убери `tests/delete.sh`",
            "Don't use tests/delete.sh anymore",
            "удали old.sh и tests/delete.sh",
            "only the project's tests instead of tests/delete.sh",
            "только тесты проекта вместо tests/delete.sh",
            "tests/delete.sh не нужен",
        ] {
            assert!(
                Intent::parse(text).has_intent_for("tests/delete.sh"),
                "{text}"
            );
        }
    }
}
