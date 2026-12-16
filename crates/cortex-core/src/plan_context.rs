//! Coordinator-supplied worker context of one plan node: the dense brief a lead
//! would hand a sub-agent (located files, findings, taken decisions, areas to
//! leave alone). The runtime only bounds and carries it; it grants no authority
//! and never replaces the node's scope.
use crate::{CoreError, CoreResult};
use serde_json::{json, Map, Value};

pub const MAX_FILES: usize = 12;
pub const MAX_PATH: usize = 512;
pub const MAX_LINES: usize = 32;

fn limit(node: usize, field: &str, limit: usize, actual: usize) -> CoreError {
    CoreError::PlanContextLimit {
        node,
        field: field.to_owned(),
        limit,
        actual,
    }
}

fn list<'a>(context: &'a Value, key: &str, node: usize) -> CoreResult<&'a [Value]> {
    match context.get(key) {
        None => Ok(&[]),
        Some(v) => {
            let items = v
                .as_array()
                .ok_or(CoreError::Refused("invalid_plan_context"))?;
            if key == "files" && items.len() > MAX_FILES {
                return Err(limit(
                    node,
                    &format!("context.{key}"),
                    MAX_FILES,
                    items.len(),
                ));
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

    for (index, file) in list(context, "files", node)?.iter().enumerate() {
        let object = file
            .as_object()
            .filter(|o| {
                o.keys()
                    .all(|k| matches!(k.as_str(), "path" | "lines" | "why"))
            })
            .ok_or(CoreError::Refused("invalid_plan_context"))?;
        let at = |name: &str| format!("context.files[{index}].{name}");
        text(
            &object.get("path").cloned().unwrap_or(Value::Null),
            node,
            &at("path"),
            MAX_PATH,
            true,
        )?;
        text(
            object.get("lines").unwrap_or(&Value::Null),
            node,
            &at("lines"),
            MAX_LINES,
            false,
        )?;
        if object
            .get("why")
            .is_some_and(|v| v.as_str().is_none_or(|s| s.trim().is_empty()))
        {
            return Err(CoreError::Refused("invalid_plan_context"));
        }
    }
    for key in ["facts", "decisions", "avoid"] {
        if list(context, key, node)?
            .iter()
            .any(|v| v.as_str().is_none_or(|s| s.trim().is_empty()))
        {
            return Err(CoreError::Refused("invalid_plan_context"));
        }
    }
    Ok(())
}

/// The union of two node contexts (first, then second, without duplicates), or
/// `None` when it would exceed a bound; the merge then keeps the nodes apart.
pub fn union(first: &Value, second: &Value) -> Option<Option<Value>> {
    if first.is_null() && second.is_null() {
        return Some(None);
    }
    let mut out = Map::new();
    for key in ["files", "facts", "decisions", "avoid"] {
        let mut seen = std::collections::HashSet::new();
        let mut items: Vec<Value> = Vec::new();
        for item in first[key]
            .as_array()
            .into_iter()
            .flatten()
            .chain(second[key].as_array().into_iter().flatten())
        {
            if item
                .as_str()
                .map_or_else(|| !items.contains(item), |s| seen.insert(s))
            {
                items.push(item.clone());
            }
        }
        if key == "files" && items.len() > MAX_FILES {
            return None;
        }
        if !items.is_empty() {
            out.insert(key.to_owned(), Value::Array(items));
        }
    }
    let merged = Value::Object(out);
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
