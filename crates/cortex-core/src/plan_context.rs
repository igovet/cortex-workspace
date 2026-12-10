//! Coordinator-supplied worker context of one plan node: the dense brief a lead
//! would hand a sub-agent (located files, findings, taken decisions, areas to
//! leave alone). The runtime only bounds and carries it; it grants no authority
//! and never replaces the node's scope.
use crate::{CoreError, CoreResult};
use serde_json::{json, Map, Value};

pub const MAX_FILES: usize = 12;
pub const MAX_FACTS: usize = 12;
pub const MAX_DECISIONS: usize = 8;
pub const MAX_AVOID: usize = 8;
pub const MAX_PATH: usize = 512;
pub const MAX_LINES: usize = 32;
pub const MAX_WHY: usize = 240;
pub const MAX_FACT: usize = 400;
pub const MAX_DECISION: usize = 400;
pub const MAX_AVOID_ITEM: usize = 240;
pub const MAX_TOTAL: usize = 6000;

fn limit(node: usize, field: &str, limit: usize, actual: usize) -> CoreError {
    CoreError::PlanContextLimit {
        node,
        field: field.to_owned(),
        limit,
        actual,
    }
}

fn chars(value: &Value) -> usize {
    value.as_str().map_or(0, |s| s.chars().count())
}

fn list<'a>(context: &'a Value, key: &str, node: usize, max: usize) -> CoreResult<&'a [Value]> {
    match context.get(key) {
        None => Ok(&[]),
        Some(v) => {
            let items = v
                .as_array()
                .ok_or(CoreError::Refused("invalid_plan_context"))?;
            if items.len() > max {
                return Err(limit(node, &format!("context.{key}"), max, items.len()));
            }
            Ok(items)
        }
    }
}

fn text(value: &Value, node: usize, field: &str, max: usize, required: bool) -> CoreResult<usize> {
    match value {
        Value::Null if !required => Ok(0),
        Value::String(s) if !s.trim().is_empty() => {
            let n = s.chars().count();
            if n > max {
                Err(limit(node, field, max, n))
            } else {
                Ok(n)
            }
        }
        _ => Err(CoreError::Refused("invalid_plan_context")),
    }
}

/// Validate the optional `context` of a plan node against the advertised bounds.
pub(crate) fn validate(node_value: &Value, node: usize) -> CoreResult<()> {
    let Some(context) = node_value.get("context") else {
        return Ok(());
    };
    let fields = context
        .as_object()
        .ok_or(CoreError::Refused("invalid_plan_context"))?;
    if fields
        .keys()
        .any(|k| !matches!(k.as_str(), "files" | "facts" | "decisions" | "avoid"))
    {
        return Err(CoreError::Refused("invalid_plan_context"));
    }
    let mut total = 0;
    for (index, file) in list(context, "files", node, MAX_FILES)?.iter().enumerate() {
        let object = file
            .as_object()
            .filter(|o| {
                o.keys()
                    .all(|k| matches!(k.as_str(), "path" | "lines" | "why"))
            })
            .ok_or(CoreError::Refused("invalid_plan_context"))?;
        let at = |name: &str| format!("context.files[{index}].{name}");
        total += text(
            &object.get("path").cloned().unwrap_or(Value::Null),
            node,
            &at("path"),
            MAX_PATH,
            true,
        )?;
        total += text(
            object.get("lines").unwrap_or(&Value::Null),
            node,
            &at("lines"),
            MAX_LINES,
            false,
        )?;
        total += text(
            object.get("why").unwrap_or(&Value::Null),
            node,
            &at("why"),
            MAX_WHY,
            false,
        )?;
    }
    for (key, max, each) in [
        ("facts", MAX_FACTS, MAX_FACT),
        ("decisions", MAX_DECISIONS, MAX_DECISION),
        ("avoid", MAX_AVOID, MAX_AVOID_ITEM),
    ] {
        for (index, item) in list(context, key, node, max)?.iter().enumerate() {
            total += text(item, node, &format!("context.{key}[{index}]"), each, true)?;
        }
    }
    if total > MAX_TOTAL {
        return Err(limit(node, "context", MAX_TOTAL, total));
    }
    Ok(())
}

/// Characters one context carries, as counted by [`validate`].
fn size(context: &Value) -> usize {
    let mut total = 0;
    for file in context["files"].as_array().into_iter().flatten() {
        total += ["path", "lines", "why"]
            .iter()
            .map(|k| chars(&file[*k]))
            .sum::<usize>();
    }
    for key in ["facts", "decisions", "avoid"] {
        total += context[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(chars)
            .sum::<usize>();
    }
    total
}

/// The union of two node contexts (first, then second, without duplicates), or
/// `None` when it would exceed a bound; the merge then keeps the nodes apart.
pub fn union(first: &Value, second: &Value) -> Option<Option<Value>> {
    if first.is_null() && second.is_null() {
        return Some(None);
    }
    let mut out = Map::new();
    for (key, max) in [
        ("files", MAX_FILES),
        ("facts", MAX_FACTS),
        ("decisions", MAX_DECISIONS),
        ("avoid", MAX_AVOID),
    ] {
        let mut items: Vec<Value> = Vec::new();
        for item in first[key]
            .as_array()
            .into_iter()
            .flatten()
            .chain(second[key].as_array().into_iter().flatten())
        {
            if !items.contains(item) {
                items.push(item.clone());
            }
        }
        if items.len() > max {
            return None;
        }
        if !items.is_empty() {
            out.insert(key.to_owned(), json!(items));
        }
    }
    let merged = Value::Object(out);
    if size(&merged) > MAX_TOTAL {
        return None;
    }
    Some((!merged.as_object().is_some_and(Map::is_empty)).then_some(merged))
}

/// The brief section of a plan node's context, or `None` when it has none.
pub fn brief(plan_node: &Value) -> Option<Value> {
    let context = plan_node.get("context").filter(|c| c.is_object())?;
    Some(json!({
        "from": "coordinator",
        "files": context["files"], "facts": context["facts"],
        "decisions": context["decisions"], "avoid": context["avoid"],
        "guidance": "The coordinator found these before assigning the node. Start from the listed files and facts instead of searching again, respect the decisions, and leave the avoid areas alone. Verify a fact before relying on it when it is cheap to do so; the node scope, not this context, decides what you may change."
    }))
}
