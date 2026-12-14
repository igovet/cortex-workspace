//! An owner selection retires exact outcomes of the current plan. The
//! replacement plan is admitted through the ordinary scheduling and review path.
use super::{domain, event_tx, plan};
use crate::{error::refuse, CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const CONFIRMED: &str = "OWNER_SCOPE_REDUCTION_CONFIRMED";
pub const CHECK_BINDINGS: &str = "verification_outcomes_by_command";

pub(super) fn validate_bindings(plan: &Value, ids: &BTreeSet<String>) -> CoreResult<()> {
    let Some(bindings) = plan.get(CHECK_BINDINGS) else {
        return Ok(());
    };
    let bindings = bindings
        .as_array()
        .ok_or(CoreError::Refused("invalid_verification_outcome_bindings"))?;
    let commands = plan["verification"].as_array().unwrap();
    let mut seen = BTreeSet::new();
    for binding in bindings {
        let argv = &binding["argv"];
        let associated = binding["outcomes"]
            .as_array()
            .filter(|ids| !ids.is_empty())
            .ok_or(CoreError::Refused("invalid_verification_outcome_bindings"))?;
        let mut distinct = BTreeSet::new();
        if !commands.contains(argv)
            || !seen.insert(argv.to_string())
            || associated.iter().any(|id| {
                id.as_str()
                    .is_none_or(|id| !ids.contains(id) || !distinct.insert(id))
            })
        {
            return refuse("invalid_verification_outcome_bindings");
        }
    }
    Ok(())
}

pub(super) fn current(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT e.payload_json FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         WHERE e.task_id=? AND e.actor='runtime' AND e.type=?
           AND json_extract(e.payload_json,'$.revision')=t.revision
           AND NOT EXISTS(SELECT 1 FROM runtime_events newer
              WHERE newer.task_id=e.task_id AND newer.id>e.id
              AND newer.type IN ('USER_STEERING','PLAN_AMENDED','VERIFICATION_REVISED'))
         ORDER BY e.id DESC LIMIT 1",
            (task, CONFIRMED),
            |r| r.get(0),
        )
        .optional()?;
    if let Some(raw) = raw {
        let confirmed: Value = serde_json::from_str(&raw)?;
        if plan_digest_matches(db, task, &confirmed)? {
            return Ok(Some(confirmed));
        }
    }
    let Some((source_event, source, text)) = latest_source(db, task)? else {
        return Ok(None);
    };
    let revised_after_source: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id>?
            AND type IN ('PLAN_AMENDED','VERIFICATION_REVISED','TASK_REOPENED'))",
        (task, source_event),
        |r| r.get(0),
    )?;
    if revised_after_source {
        return Ok(None);
    }
    let Some(ids) = exact_exclusions(db, task, &text)? else {
        return Ok(None);
    };
    match build_decision(db, task, source_event, &source, &ids) {
        Ok(mut decision) => {
            decision["confirmation"] = json!("direct_owner_message");
            Ok(Some(decision))
        }
        Err(CoreError::Refused(
            "scope_reduction_outcomes_invalid" | "scope_reduction_not_expected",
        )) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn summary(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    current(db, task)
}

pub(super) fn without_excluded(previous: &Value, decision: &Value) -> Value {
    let mut previous = previous.clone();
    if let Some(outcomes) = previous["outcomes"].as_array_mut() {
        outcomes.retain(|outcome| !excludes(decision, &outcome["id"]));
    }
    previous
}

pub(super) fn excludes(decision: &Value, id: &Value) -> bool {
    decision["outcomes"]
        .as_array()
        .is_some_and(|items| items.iter().any(|o| o["id"] == *id))
}

pub(super) fn retire_check(decision: &Value, argv: &Value) -> bool {
    decision["retired_verification"]
        .as_array()
        .is_some_and(|list| list.contains(argv))
}

fn latest_source(db: &Connection, task: &str) -> CoreResult<Option<(i64, String, String)>> {
    Ok(db.query_row(
        "SELECT id,json_extract(payload_json,'$.request'),json_extract(payload_json,'$.text')
         FROM runtime_events WHERE task_id=?1 AND type='USER_STEERING' AND actor='runtime'
            AND json_type(payload_json,'$.request')='text' AND json_type(payload_json,'$.text')='text'
            AND id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='USER_STEERING')
            AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='PLAN_ACCEPTED'),0)",
        [task], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?)
}

fn exact_exclusions(db: &Connection, task: &str, text: &str) -> CoreResult<Option<Vec<Value>>> {
    if let Some(ids) = directive_ids(text) {
        return Ok(Some(ids));
    }
    let Some(previous) = plan::plan_in_force(db, task)? else {
        return Ok(None);
    };
    let Some(outcomes) = plan::stored_outcomes(&previous) else {
        return Ok(None);
    };
    // These are complete, imperative clauses. Merely mentioning an exclusion
    // inside a quote, example, hypothetical or conditional grants no authority.
    let text = text.trim().trim_end_matches(['.', '!']);
    if let Some(id) =
        exclusion_target(text).and_then(|target| named_outcome(&previous, &outcomes, target))
    {
        return Ok(Some(vec![id.clone()]));
    }
    let mut clauses = text.splitn(2, [',', ';']);
    let first = clauses.next().unwrap_or_default().trim();
    let remaining = clauses.next().map(str::trim);
    if let Some(id) =
        exclusion_target(first).and_then(|target| named_outcome(&previous, &outcomes, target))
    {
        let matching_remainder = remaining.is_some_and(|clause| {
            after_any(
                clause,
                &["выполнить только ", "выполни только ", "do only "],
            )
            .and_then(|target| named_outcome(&previous, &outcomes, target))
            .is_some_and(|keep| outcomes.len() == 2 && keep != id)
        });
        if matching_remainder {
            return Ok(Some(vec![id.clone()]));
        }
    }
    let first = first.to_lowercase();
    let remaining = remaining.map(str::to_lowercase);
    let Some(excluded) = ordinal_exclusion(&first) else {
        return Ok(None);
    };
    let requested = remaining.as_deref().and_then(ordinal_remainder);
    if requested != Some(1 - excluded) || outcomes.len() != 2 {
        return Ok(None);
    }
    // A reference to the first or second action follows plan task order, not
    // outcome order. It is exact only when both actions map one-to-one.
    let Some(tasks) = previous["tasks"]
        .as_array()
        .filter(|tasks| tasks.len() == 2)
    else {
        return Ok(None);
    };
    let first = sole_outcome(&tasks[0]);
    let second = sole_outcome(&tasks[1]);
    if first.is_none() || second.is_none() || first == second {
        return Ok(None);
    }
    Ok(sole_outcome(&tasks[excluded]).map(|id| vec![id.clone()]))
}

fn directive_ids(text: &str) -> Option<Vec<Value>> {
    text.trim()
        .lines()
        .map(|line| {
            let id = line.trim().strip_prefix("exclude-outcome: ")?.trim();
            plan::outcome_id(&json!(id)).map(|_| json!(id))
        })
        .collect()
}

fn after_any<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|prefix| text.strip_prefix(prefix))
}

fn named_outcome<'a>(plan: &Value, outcomes: &'a [Value], target: &str) -> Option<&'a Value> {
    let quoted = [('«', '»'), ('“', '”'), ('‘', '’'), ('"', '"'), ('`', '`')]
        .into_iter()
        .find_map(|(start, end)| target.strip_prefix(start)?.strip_suffix(end));
    let name = quoted.unwrap_or(target);
    let labeled_outcomes = plan["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| quoted.is_some() && (node["objective"] == name || node["id"] == name))
        .filter_map(sole_outcome)
        .collect::<Vec<_>>();
    let mut matching = outcomes.iter().filter(|outcome| {
        outcome["id"] == name
            || quoted.is_some() && outcome["statement"] == name
            || labeled_outcomes.contains(&&outcome["id"])
    });
    let outcome = matching.next()?;
    matching.next().is_none().then_some(&outcome["id"])
}

fn exclusion_target(clause: &str) -> Option<&str> {
    after_any(
        clause,
        &[
            "Исключаю ",
            "Исключи ",
            "Исключить ",
            "Skip ",
            "Exclude ",
            "исключаю ",
            "исключи ",
            "исключить ",
            "skip ",
            "exclude ",
        ],
    )
    .or_else(|| clause.strip_suffix(" исключаю"))
}

fn ordinal_exclusion(clause: &str) -> Option<usize> {
    ordinal(exclusion_target(clause)?)
}

fn ordinal_remainder(clause: &str) -> Option<usize> {
    ordinal(after_any(
        clause,
        &["выполнить только ", "выполни только ", "do only "],
    )?)
}

fn ordinal(target: &str) -> Option<usize> {
    match target {
        "первое" | "первое действие" | "the first action" | "the first" => {
            Some(0)
        }
        "второе" | "второе действие" | "the second action" | "the second" => {
            Some(1)
        }
        _ => None,
    }
}

fn sole_outcome(node: &Value) -> Option<&Value> {
    let associated = node["delivers"].as_array().filter(|ids| ids.len() == 1)?;
    associated.first()
}

pub(super) fn prepare(db: &Connection, task: &str, request: &Value) -> CoreResult<Value> {
    let (source_event, source, _) = latest_source(db, task)?
        .filter(|(_, source, _)| request["source_request"] == source.as_str())
        .ok_or(CoreError::Refused("scope_reduction_source_required"))?;
    let (state, _) = domain::task_tx(db, task)?;
    if !matches!(
        state,
        crate::TaskState::Planning | crate::TaskState::Reconciling
    ) || current(db, task)?.is_some()
    {
        return refuse("scope_reduction_not_expected");
    }
    let ids = request["exclude_outcomes"]
        .as_array()
        .ok_or(CoreError::Refused("scope_reduction_outcomes_invalid"))?;
    build_decision(db, task, source_event, &source, ids)
}

fn build_decision(
    db: &Connection,
    task: &str,
    steering: i64,
    source: &str,
    ids: &[Value],
) -> CoreResult<Value> {
    let (_, revision) = domain::task_tx(db, task)?;
    let raw = stored_plan(db, task)?.ok_or(CoreError::Refused("scope_reduction_not_expected"))?;
    let previous: Value = serde_json::from_str(&raw)?;
    let outcomes = plan::stored_outcomes(&previous)
        .ok_or(CoreError::Refused("scope_reduction_not_expected"))?;
    if ids.is_empty()
        || ids.len() >= outcomes.len()
        || !ids.iter().all(|id| outcomes.iter().any(|o| o["id"] == *id))
        || ids
            .iter()
            .filter_map(Value::as_str)
            .collect::<BTreeSet<_>>()
            .len()
            != ids.len()
    {
        return refuse("scope_reduction_outcomes_invalid");
    }
    let outcomes = outcomes
        .into_iter()
        .filter(|o| ids.contains(&o["id"]))
        .map(|o| plan::verbatim(&o))
        .collect::<Vec<_>>();
    let peer = super::peer_verification::outstanding(db, task)?;
    let retired = previous[CHECK_BINDINGS]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|binding| {
            !peer.contains(&binding["argv"])
                && previous["verification"]
                    .as_array()
                    .is_some_and(|commands| commands.contains(&binding["argv"]))
                && binding["outcomes"].as_array().is_some_and(|associated| {
                    !associated.is_empty() && associated.iter().all(|id| ids.contains(id))
                })
        })
        .map(|binding| binding["argv"].clone())
        .collect::<Vec<_>>();
    Ok(
        json!({"source_request":source,"source_event":steering,"revision":revision,
        "plan_digest":crate::digest(raw.as_bytes()),"outcomes":outcomes,"retired_verification":retired}),
    )
}

pub(super) fn record_answer(
    db: &Transaction<'_>,
    task: &str,
    saved: &Value,
    question: &str,
    text: &str,
    selection: Option<usize>,
) -> CoreResult<()> {
    let Some(decision) = saved.get("scope_reduction") else {
        return Ok(());
    };
    // ACP prompts can return the exact runtime-generated label as text.
    let confirmed = match selection {
        Some(index) => index == 0,
        None => saved["options"][0].as_str() == Some(text.trim()),
    };
    if !confirmed {
        return Ok(());
    }
    check_waiting(db, task, decision)?;
    let mut bound = decision.clone();
    bound["question_id"] = json!(question);
    event_tx(db, task, CONFIRMED, bound)?;
    Ok(())
}

fn check_waiting(db: &Connection, task: &str, decision: &Value) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    let valid_source: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='USER_STEERING'
         GROUP BY task_id HAVING max(id)=?)",
        (task, decision["source_event"].as_i64()),
        |r| r.get(0),
    )?;
    if state != crate::TaskState::WaitingUser
        || decision["revision"] != revision
        || !valid_source
        || !plan_digest_matches(db, task, decision)?
    {
        return refuse("scope_reduction_changed");
    }
    Ok(())
}

fn stored_plan(db: &Connection, task: &str) -> CoreResult<Option<String>> {
    Ok(db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?)
}

fn plan_digest_matches(db: &Connection, task: &str, scope: &Value) -> CoreResult<bool> {
    Ok(stored_plan(db, task)?
        .is_some_and(|raw| scope["plan_digest"] == crate::digest(raw.as_bytes())))
}

pub const APPLIED: &str = "OWNER_SCOPE_REDUCTION_APPLIED";

pub(super) fn active_baseline(previous: &Value, scope: &Value) -> Value {
    let mut baseline = without_excluded(previous, scope);
    baseline["verification"]
        .as_array_mut()
        .unwrap()
        .retain(|argv| !retire_check(scope, argv));
    prune_bindings(&mut baseline);
    if let Some(bindings) = baseline
        .get_mut(CHECK_BINDINGS)
        .and_then(Value::as_array_mut)
    {
        bindings.retain_mut(|binding| {
            let ids = binding["outcomes"].as_array_mut().unwrap();
            ids.retain(|id| !excludes(scope, id));
            !ids.is_empty()
        });
    }
    if let Some(inputs) = baseline
        .get_mut("verification_requires_outcomes")
        .and_then(Value::as_array_mut)
    {
        inputs.retain(|id| !excludes(scope, id));
    }
    baseline
}

pub(super) fn prune_bindings(plan: &mut Value) {
    let checks = plan["verification"].as_array().cloned().unwrap_or_default();
    if let Some(bindings) = plan.get_mut(CHECK_BINDINGS).and_then(Value::as_array_mut) {
        bindings.retain(|entry| checks.contains(&entry["argv"]));
    }
}

fn applied(db: &Connection, task: &str) -> CoreResult<Vec<(i64, Value)>> {
    let mut statement = db.prepare(
        "SELECT e.id,e.payload_json FROM runtime_events e
         WHERE e.task_id=? AND e.type=? AND e.actor='runtime'
            AND NOT EXISTS(SELECT 1 FROM runtime_events reset
              WHERE reset.task_id=e.task_id AND reset.id>e.id AND reset.type='TASK_REOPENED'
              AND json_extract(reset.payload_json,'$.origin')='owner_rework')
         ORDER BY e.id DESC",
    )?;
    let rows = statement.query_map((task, APPLIED), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    rows.map(|row| {
        let (event, raw) = row?;
        Ok((event, serde_json::from_str(&raw)?))
    })
    .collect()
}

pub fn review_exclusions(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let active = plan::task_outcomes(db, task)?.unwrap_or_default();
    let mut seen = BTreeSet::new();
    let mut exclusions = Vec::new();
    for (_, scope) in applied(db, task)? {
        for outcome in scope["outcomes"].as_array().into_iter().flatten() {
            if active.iter().any(|current| current["id"] == outcome["id"])
                || !seen.insert(outcome["id"].to_string())
            {
                continue;
            }
            exclusions.push(
                json!({"outcome":outcome,"source_event":scope["source_event"],
                "source_request":scope["source_request"],"question_id":scope["question_id"]}),
            );
        }
    }
    Ok(exclusions)
}

pub(super) fn keep_exclusions(
    db: &Connection,
    task: &str,
    previous: &Value,
    proposal: &Value,
) -> CoreResult<()> {
    let mut seen = BTreeSet::new();
    let current = plan::stored_outcomes(previous).unwrap_or_default();
    let source = latest_source(db, task)?;
    for (event, scope) in applied(db, task)? {
        let Some(excluded) = scope["outcomes"].as_array() else {
            continue;
        };
        let authorized = source.as_ref().and_then(|(source_event, _, text)| {
            if *source_event <= event {
                return None;
            }
            after_any(
                text.trim().trim_end_matches(['.', '!']),
                &[
                    "Include ",
                    "include ",
                    "Включи ",
                    "включи ",
                    "Верни ",
                    "верни ",
                ],
            )
            .and_then(|target| named_outcome(&Value::Null, excluded, target))
        });
        for outcome in excluded {
            if !seen.insert(outcome["id"].to_string())
                || authorized == Some(&outcome["id"])
                || current.iter().any(|item| item["id"] == outcome["id"])
            {
                continue;
            }
            if proposal["outcomes"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|item| {
                    item["id"] == outcome["id"] || item["statement"] == outcome["statement"]
                })
            {
                return refuse("scope_reduction_outcome_reintroduced");
            }
        }
    }
    Ok(())
}

pub(super) fn apply_replacement(
    previous: &Value,
    scope: &Value,
    next: &mut Value,
) -> CoreResult<()> {
    if next["outcomes"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|o| excludes(scope, &o["id"]))
    {
        return refuse("scope_reduction_outcome_still_active");
    }
    if previous["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|node| {
            node["delivers"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty() && ids.iter().all(|id| excludes(scope, id)))
                && next["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|n| n["id"] == node["id"])
        })
    {
        return refuse("scope_reduction_task_still_active");
    }
    if let Some(review) = previous.get("private_handoff_review") {
        if next
            .get("private_handoff_review")
            .is_some_and(|new| new != review)
        {
            return refuse("scope_reduction_review_changed");
        }
        next["private_handoff_review"] = review.clone();
    }
    let checks = next["verification"].as_array_mut().unwrap();
    if checks.iter().any(|argv| retire_check(scope, argv)) {
        return refuse("scope_reduction_check_still_active");
    }
    for argv in previous["verification"].as_array().into_iter().flatten() {
        if !retire_check(scope, argv) && !checks.contains(argv) {
            checks.push(argv.clone());
        }
    }
    Ok(())
}

pub(super) fn retain_bindings(db: &Connection, task: &str, next: &mut Value) -> CoreResult<()> {
    let Some(previous) = plan::plan_in_force(db, task)? else {
        return Ok(());
    };
    let scope = current(db, task)?;
    let mut bindings = next[CHECK_BINDINGS].as_array().cloned().unwrap_or_default();
    for stored in previous[CHECK_BINDINGS].as_array().into_iter().flatten() {
        let Some(command_index) = next["verification"]
            .as_array()
            .and_then(|checks| checks.iter().position(|argv| argv == &stored["argv"]))
        else {
            continue;
        };
        let mut inherited = stored.clone();
        if let Some(scope) = &scope {
            inherited["outcomes"]
                .as_array_mut()
                .unwrap()
                .retain(|id| !excludes(scope, id));
        }
        if inherited["outcomes"] == json!([]) {
            continue;
        }
        if let Some(submitted) = bindings
            .iter()
            .find(|item| item["argv"] == inherited["argv"])
        {
            let ids = |entry: &Value| {
                entry["outcomes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(Value::to_string)
                    .collect::<BTreeSet<_>>()
            };
            if ids(submitted) != ids(&inherited) {
                return Err(CoreError::VerificationOutcomeBindingChanged {
                    command_index,
                    submitted: submitted["outcomes"].clone(),
                    inherited: inherited["outcomes"].clone(),
                });
            }
        } else {
            bindings.push(inherited);
        }
    }
    if !bindings.is_empty() {
        next[CHECK_BINDINGS] = json!(bindings);
    }
    Ok(())
}

// Match the entire object, never a keyword or fragment of the statement.
// "Perform the excluded action." also names "excluded action".
fn directed_outcomes(text: &str, outcomes: &[Value], ids: &[Value]) -> bool {
    let targets = super::owner_retirement::removal_targets(text);
    if targets.is_empty() {
        return false;
    }
    let aliases: Vec<_> = outcomes
        .iter()
        .map(|outcome| {
            let statement = outcome["statement"]
                .as_str()
                .unwrap_or("")
                .trim_end_matches('.');
            let mut names = vec![outcome["id"].as_str().unwrap_or(""), statement];
            if let Some(name) = statement
                .strip_prefix("Perform the ")
                .filter(|s| s.split_whitespace().count() > 1)
            {
                names.push(name);
            }
            names.retain(|name| !name.is_empty());
            names
        })
        .collect();
    let words: Vec<_> = text
        .split_whitespace()
        .map(|w| w.trim_matches([',', ';', '.', '!', '"', '\'', '`', '«', '»', '“', '”']))
        .collect();
    ids.iter().all(|id| {
        let Some(index) = outcomes.iter().position(|o| o["id"] == *id) else {
            return false;
        };
        let names = &aliases[index];
        let exact = targets.iter().any(|target| {
            names.contains(&target.as_str())
                && aliases
                    .iter()
                    .filter(|other| other.contains(&target.as_str()))
                    .count()
                    == 1
        });
        if !exact {
            return false;
        }
        // A second reference by another name can qualify or contradict
        // this instruction. Count overlapping aliases as one mention.
        let mut ends = BTreeSet::new();
        for name in names {
            let phrase: Vec<_> = name.split_whitespace().collect();
            if phrase.is_empty() {
                continue;
            }
            for (at, span) in words.windows(phrase.len()).enumerate() {
                if span == phrase.as_slice() {
                    ends.insert(at + phrase.len());
                }
            }
        }
        ends.len() == 1
    })
}

/// The coordinator cites an owner message of the current revision whose removal or
/// replacement intent already says the outcomes go: the runtime confirms the scope
/// reduction itself (`confirmed_by: owner_steering`, with the message id and quoted
/// text) instead of asking again. A message without that intent, an unknown source,
/// or any other state returns `None` and the ordinary question path applies.
pub(super) fn auto_confirm(
    db: &Transaction<'_>,
    task: &str,
    request: &Value,
) -> CoreResult<Option<Value>> {
    let Some(source) = request["source_request"].as_str() else {
        return Ok(None);
    };
    let (state, _) = domain::task_tx(db, task)?;
    if !matches!(
        state,
        crate::TaskState::Planning | crate::TaskState::Reconciling
    ) || current(db, task)?.is_some()
    {
        return Ok(None);
    }
    let Some((event, _, text)) = latest_source(db, task)?.filter(|(_, key, _)| key == source)
    else {
        return Ok(None);
    };
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id>?
            AND type IN ('PLAN_AMENDED','VERIFICATION_REVISED','TASK_REOPENED'))",
        (task, event),
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let ids = request["exclude_outcomes"]
        .as_array()
        .ok_or(CoreError::Refused("scope_reduction_outcomes_invalid"))?;
    let mut decision = build_decision(db, task, event, source, ids)?;
    let Some(outcomes) = plan::plan_in_force(db, task)?
        .as_ref()
        .and_then(plan::stored_outcomes)
    else {
        return Ok(None);
    };
    if !directed_outcomes(&text, &outcomes, ids) {
        return Ok(None);
    }
    decision["confirmed_by"] = json!("owner_steering");
    decision["owner_event"] = json!(event);
    decision["owner_text"] = json!(text.chars().take(1000).collect::<String>());
    event_tx(db, task, CONFIRMED, decision.clone())?;
    Ok(Some(
        json!({"accepted":true,"scope_reduction":"confirmed_by_owner_steering",
        "owner_event":event,"excluded_outcomes":ids,
        "retired_verification":decision["retired_verification"],
        "next":"Submit the replacement plan without those outcomes and their exclusively bound checks."}),
    ))
}
