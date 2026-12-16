use crate::{lifecycle::plan, CoreResult};
use rusqlite::Connection;
use std::collections::BTreeSet;

fn decimal(value: &str) -> bool {
    !value.is_empty() && value.len() <= 9 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn numeric_test(program: &str, prefix: &str, suffix: &str) -> bool {
    program
        .strip_prefix(prefix)
        .and_then(|tail| tail.strip_suffix(suffix))
        .is_some_and(decimal)
}

fn awk_tokens(mut script: &str) -> Option<Vec<&str>> {
    if script.len() > 256 || !script.is_ascii() {
        return None;
    }
    let mut tokens = Vec::new();
    loop {
        script = script.trim_start_matches([' ', '\t']);
        let Some(first) = script.bytes().next() else {
            return Some(tokens);
        };
        let width = match first {
            b'{' | b'}' | b'(' | b')' => 1,
            b'!' if script.starts_with("!=") => 2,
            b'$' if matches!(script.as_bytes().get(1), Some(b'0' | b'1')) => 2,
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => script
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric())
                .count(),
            _ => return None,
        };
        let (token, tail) = script.split_at(width);
        tokens.push(token);
        script = tail;
    }
}

fn awk_line_test(script: &str) -> bool {
    let Some(tokens) = awk_tokens(script) else {
        return false;
    };
    let suffix = match tokens.as_slice() {
        ["{", "if", "(", left, "!=", right, ")", "exit", "1", "}", suffix @ ..]
        | [left, "!=", right, "{", "exit", "1", "}", suffix @ ..]
            if matches!((*left, *right), ("NR", "$0" | "$1") | ("$0" | "$1", "NR")) =>
        {
            suffix
        }
        tokens => tokens,
    };
    match suffix {
        ["END", "{", "exit", "NR", "!=", count, "}"]
        | ["END", "{", "if", "(", "NR", "!=", count, ")", "exit", "1", "}"] => decimal(count),
        _ => false,
    }
}

fn literal_project_file(path: &str) -> bool {
    !path.starts_with('-')
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
}

/// A direct check whose only project input is one literal file. Keep this
/// grammar shared by reservation, snapshot execution and receipt validation.
pub fn scoped_verification_file(argv: &[String]) -> Option<&str> {
    let path = match argv {
        [program, flag, path]
            if matches!(program.as_str(), "wc" | "/usr/bin/wc") && flag == "-l" =>
        {
            path
        }
        [program, flag, separator, path]
            if matches!(program.as_str(), "wc" | "/usr/bin/wc")
                && flag == "-l"
                && separator == "--" =>
        {
            path
        }
        [program, flag, pattern, path]
            if matches!(program.as_str(), "grep" | "/usr/bin/grep")
                && flag == "-q"
                && numeric_test(pattern, "^", "$") =>
        {
            path
        }
        [program, script, path]
            if matches!(program.as_str(), "awk" | "/usr/bin/awk") && awk_line_test(script) =>
        {
            path
        }
        _ => return None,
    };
    literal_project_file(path).then_some(path.as_str())
}

/// A single opaque check keeps the entire plan on the ordinary checkout path.
pub fn scoped_verification_inputs(db: &Connection, task: &str) -> CoreResult<Option<Vec<String>>> {
    let Some(plan) = plan::plan_in_force(db, task)? else {
        return Ok(None);
    };
    let Ok(commands) = plan::verification(&plan["verification"]) else {
        return Ok(None);
    };
    Ok(commands
        .iter()
        .map(|argv| scoped_verification_file(argv).map(str::to_owned))
        .collect::<Option<BTreeSet<_>>>()
        .map(|paths| paths.into_iter().collect()))
}

/// Durable selection of ordinary verification for a revision whose scoped
/// inputs could not be sealed. Admission must see this before any live launch.
pub fn scoped_verification_fallback(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events
         WHERE task_id=?1 AND actor='runtime' AND type='SCOPED_VERIFICATION_FALLBACK'
           AND json_extract(payload_json,'$.revision')=?2)",
        (task, revision),
        |row| row.get(0),
    )?)
}

pub(super) fn unsealed_verification_active(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_requests i
         WHERE i.task_id=?1 AND i.actor='native-verifier'
           AND i.operation='native_verification_intent'
           AND json_extract(i.result_json,'$.revision')=?2
           AND json_extract(i.result_json,'$.scoped_copy') IS NOT 1
           AND NOT EXISTS(SELECT 1 FROM runtime_requests f WHERE f.task_id=i.task_id
               AND f.actor='native-verifier-finish' AND f.request_key=i.request_key
               AND f.operation='native_verification_finished'))",
        (task, revision),
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(argv: &[&str]) -> Option<String> {
        scoped_verification_file(&argv.iter().map(|arg| (*arg).into()).collect::<Vec<_>>())
            .map(str::to_owned)
    }

    #[test]
    fn only_audited_direct_checks_identify_one_file() {
        for argv in [
            vec!["wc", "-l", "folder/file.txt"],
            vec!["/usr/bin/wc", "-l", "--", "folder/file.txt"],
            vec!["grep", "-q", "^48$", "folder/file.txt"],
            vec!["awk", "END {exit NR!=48}", "folder/file.txt"],
            vec!["awk", " END { exit\tNR != 72 } ", "folder/file.txt"],
            vec![
                "awk",
                "$1!=NR{exit 1}END{if(NR!=17)exit 1}",
                "folder/file.txt",
            ],
            vec![
                "awk",
                "{ if ($0 != NR) exit 1 } END { if (NR != 48) exit 1 }",
                "folder/file.txt",
            ],
            vec![
                "awk",
                "NR != $1 { exit 1 } END { if (NR != 48) exit 1 }",
                "folder/file.txt",
            ],
        ] {
            assert_eq!(file(&argv).as_deref(), Some("folder/file.txt"), "{argv:?}");
        }
        for path in [
            "-",
            "-f",
            "/etc/passwd",
            "../file",
            "dir/../file",
            "./file",
            ".git/config",
            "dir//file",
            "dir/*",
            "x=file",
            "dir/",
            "dir/.",
        ] {
            assert_eq!(file(&["wc", "-l", path]), None, "{path}");
        }
        for argv in [
            vec!["sh", "-c", "wc -l file"],
            vec!["./wc", "-l", "file"],
            vec!["wc", "-l", "file", "other"],
            vec!["grep", "-rq", "^48$", "file"],
            vec!["grep", "-q", ".*", "file"],
            vec!["awk", "END {exit NR!=48; system(\"true\")}", "file"],
            vec!["awk", "END {exit1}", "file"],
            vec!["awk", "$10!=NR{exit 1} END{exit NR!=12}", "file"],
            vec!["awk", "END{exit\nNR!=12}", "file"],
            vec!["awk", "BEGIN { getline < \"other\" }", "file"],
            vec!["awk", "END {exit NR!=48}", "x=file"],
        ] {
            assert_eq!(file(&argv), None, "{argv:?}");
        }
    }

    #[test]
    fn mixed_plans_keep_the_checkout_and_known_files_are_deduplicated() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_tasks (task_id TEXT, plan_json TEXT);
             INSERT INTO runtime_tasks VALUES ('task', NULL);",
        )
        .unwrap();
        let wc = json!(["wc", "-l", "z.txt"]);
        let grep = json!(["grep", "-q", "^1$", "a.txt"]);
        for (commands, expected) in [
            (
                json!([wc, grep, wc]),
                Some(vec!["a.txt".to_owned(), "z.txt".to_owned()]),
            ),
            (json!([wc, ["npm", "test"]]), None),
            (json!([wc, ["cortex-verify-container"]]), None),
            (json!([]), None),
        ] {
            db.execute(
                "UPDATE runtime_tasks SET plan_json=?",
                [json!({"verification":commands}).to_string()],
            )
            .unwrap();
            assert_eq!(scoped_verification_inputs(&db, "task").unwrap(), expected);
        }
    }
}
