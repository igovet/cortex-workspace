//! A failed read-only metadata query may be superseded by a verified final
//! status for the dispatched run. The dispatch and original failure are history.
use super::Run;
use serde_json::Value;

pub(super) fn malformed_query(argv: &Value) -> Option<&str> {
    let a = argv.as_array()?;
    if a.len() != 6 || a[0] != "gh" || a[1] != "run" || a[2] != "view" || a[4] != "--json" {
        return None;
    }
    let id = a[3].as_str()?;
    let fields = a[5].as_str()?;
    (id.parse::<u64>().ok()?.to_string() == id
        && fields.split(',').filter(|f| *f == "runNumber").count() == 1
        && fields
            .split(',')
            .all(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_alphanumeric())))
    .then_some(id)
}

fn context(a: &Run, b: &Run) -> bool {
    a.identity()
        && b.identity()
        && a.operation == b.operation
        && a.receipt["profile"] == b.receipt["profile"]
        && a.receipt["cwd"] == b.receipt["cwd"]
        && a.receipt.get("checkout") == b.receipt.get("checkout")
}

pub(super) fn related(bad: &Run, candidate: &Run) -> bool {
    let Some(id) = malformed_query(&bad.receipt["argv"]) else {
        return false;
    };
    let a = &candidate.receipt["argv"];
    context(bad, candidate)
        && (a[0] == "gh"
            && ((a[1] == "workflow" && a[2] == "run")
                || (a[1] == "run" && a[2] == "view" && a[3] == id))
            || a[0] == "git" && a[1] == "push")
}

fn body<'a>(run: &'a Run, runs: &[Run]) -> Option<&'a str> {
    (run.complete()
        && run.unique_reference(runs)
        && run.receipt["verified_output_body"] == true
        && run.receipt["output_truncated"] != true
        && run.receipt["runtime_verification"].is_null())
    .then(|| run.receipt["output"].as_str())?
}

pub(super) fn superseding_status<'a>(
    bad: &Run,
    runs: &'a [Run],
    checks: &[Value],
) -> Option<&'a str> {
    let id = malformed_query(&bad.receipt["argv"])?;
    if bad.receipt["required_workflow_query"] == true
        || bad.receipt["exit_code"] != 1
        || body(bad, runs)?.lines().next()? != "Unknown JSON field: \"runNumber\""
    {
        return None;
    }
    let matching = |r: &&Run| related(bad, r);
    let dispatch = runs
        .iter()
        .filter(matching)
        .filter(|r| r.order < bad.order && r.receipt["argv"][1] == "workflow")
        .max_by_key(|r| r.order)?;
    let argv = dispatch.receipt["argv"].as_array()?;
    if argv.len() != 6 || argv[4] != "--ref" || dispatch.receipt["exit_code"] != 0 {
        return None;
    }
    let branch = argv[5].as_str()?;
    let url = body(dispatch, runs)?.trim();
    let repo = url
        .strip_prefix("https://github.com/")?
        .strip_suffix(&format!("/actions/runs/{id}"))?;
    let (owner, name) = repo.split_once('/')?;
    if [owner, name].iter().any(|s| {
        s.is_empty()
            || !s
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    }) {
        return None;
    }

    let push = runs
        .iter()
        .filter(matching)
        .filter(|r| r.order < dispatch.order && r.receipt["argv"][0] == "git")
        .max_by_key(|r| r.order)?;
    if push.receipt["exit_code"] != 0
        || push.receipt["argv"] != serde_json::json!(["git", "push", "origin", branch])
    {
        return None;
    }
    let mut lines = body(push, runs)?.trim().lines();
    let dest = lines.next()?.strip_prefix("To ")?;
    if dest != format!("github.com:{repo}.git") && dest != format!("https://github.com/{repo}.git")
    {
        return None;
    }
    let fields: Vec<_> = lines.next()?.split_ascii_whitespace().collect();
    if fields.len() != 4 || fields[1..] != [branch, "->", branch] || lines.next().is_some() {
        return None;
    }
    let (_, pushed) = fields[0].split_once("..")?;
    if pushed.len() < 7 || !pushed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let mut correct = bad.receipt["argv"].clone();
    correct[5] = Value::String(
        correct[5]
            .as_str()?
            .split(',')
            .map(|f| if f == "runNumber" { "number" } else { f })
            .collect::<Vec<_>>()
            .join(","),
    );
    let queries: Vec<_> = runs
        .iter()
        .filter(matching)
        .filter(|r| r.order > dispatch.order && r.receipt["argv"] == correct)
        .collect();
    let last = queries.iter().max_by_key(|r| r.order).copied()?;
    if last.order <= bad.order
        || !checks.iter().any(|c| {
            c["tool_call_ref"] == last.reference()
                && c["outcome"] == "passed"
                && c["evidence_strength"] == "verified"
        })
    {
        return None;
    }
    if runs.iter().any(|r| {
        r.order > bad.order && !r.identity() && !r.never_launched()
            || r.order > last.order && r.same(bad)
    }) {
        return None;
    }
    // Git often abbreviates the pushed object. In that case bind the final
    // full SHA to an independent earlier observation of this same run.
    if pushed.len() != 40 && !queries.iter().any(|r| r.order < last.order) {
        return None;
    }
    let mut identity = None;
    for run in queries {
        if run.receipt["exit_code"] != 0 {
            return None;
        }
        let status: Value = serde_json::from_str(body(run, runs)?).ok()?;
        let sha = status["headSha"].as_str()?;
        let number = status["number"].as_u64()?;
        if status["databaseId"].as_u64()?.to_string() != id
            || status["url"] != url
            || status["headBranch"] != branch
            || number == 0
            || sha.len() != 40
            || !sha.bytes().all(|b| b.is_ascii_hexdigit())
            || !sha.starts_with(pushed)
            || identity
                .as_ref()
                .is_some_and(|(h, n)| h != sha || *n != number)
        {
            return None;
        }
        identity = Some((sha.to_owned(), number));
        if run.reference() == last.reference()
            && (status["status"] != "completed" || status["conclusion"] != "success")
        {
            return None;
        }
    }
    Some(last.reference())
}
