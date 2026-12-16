//! Minimal JSON-schema validator for the subset used by `resources/tools.json`.
//!
//! Supported: type (string or array), const, enum, allOf, anyOf, oneOf, not, if/then/else,
//! minLength/maxLength/pattern, minimum/maximum, required, properties, additionalProperties
//! (false only, like the source), minItems/maxItems/uniqueItems, items (single schema).
//! Annotation keywords (description, title, default, examples) are ignored.
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaError {
    /// Path such as `arguments.plan.tasks[0].id`.
    pub field: String,
    pub reason: &'static str,
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.reason)
    }
}

pub fn validate(schema: &Value, v: &Value) -> Result<(), SchemaError> {
    let mut path = String::from("arguments");
    valid(schema, v, 0, &mut path).map_err(|reason| SchemaError { field: path, reason })
}

fn type_matches(t: &Value, v: &Value) -> bool {
    match t.as_str() {
        Some("object") => v.is_object(),
        Some("array") => v.is_array(),
        Some("string") => v.is_string(),
        Some("integer") => {
            v.as_i64().is_some()
                || v.as_u64().is_some()
                || v.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        Some("number") => v.is_number(),
        Some("boolean") => v.is_boolean(),
        Some("null") => v.is_null(),
        _ => false,
    }
}

fn valid(s: &Value, v: &Value, depth: usize, path: &mut String) -> Result<(), &'static str> {
    if depth > 64 {
        return Err("depth_limit");
    }
    if s.is_boolean() {
        return if s.as_bool() == Some(true) { Ok(()) } else { Err("schema_false") };
    }
    if let Some(t) = s.get("type") {
        let ok = match t.as_array() {
            Some(types) => types.iter().any(|t| type_matches(t, v)),
            None => type_matches(t, v),
        };
        if !ok {
            return Err("wrong_type");
        }
    }
    if let Some(expected) = s.get("const") {
        if expected != v {
            return Err("invalid_const");
        }
    }
    if let Some(a) = s.get("enum").and_then(Value::as_array) {
        if !a.contains(v) {
            return Err("invalid_enum");
        }
    }
    if let Some(a) = s.get("allOf").and_then(Value::as_array) {
        for sub in a {
            valid(sub, v, depth + 1, path)?;
        }
    }
    if let Some(a) = s.get("anyOf").and_then(Value::as_array) {
        if !a.iter().any(|s| valid(s, v, depth + 1, &mut path.clone()).is_ok()) {
            return Err("no_matching_alternative");
        }
    }
    if let Some(a) = s.get("oneOf").and_then(Value::as_array) {
        let n = a
            .iter()
            .filter(|s| valid(s, v, depth + 1, &mut path.clone()).is_ok())
            .count();
        if n != 1 {
            return Err("not_exactly_one_alternative");
        }
    }
    if let Some(n) = s.get("not") {
        if valid(n, v, depth + 1, &mut path.clone()).is_ok() {
            return Err("excluded_value");
        }
    }
    if let Some(i) = s.get("if") {
        let branch = if valid(i, v, depth + 1, &mut path.clone()).is_ok() {
            s.get("then")
        } else {
            s.get("else")
        };
        if let Some(b) = branch {
            valid(b, v, depth + 1, path)?;
        }
    }
    if let Some(text) = v.as_str() {
        let len = text.chars().count() as u64;
        if s["minLength"].as_u64().is_some_and(|n| len < n)
            || s["maxLength"].as_u64().is_some_and(|n| len > n)
        {
            return Err("string_length");
        }
        if let Some(p) = s["pattern"].as_str() {
            if !regex::Regex::new(p).is_ok_and(|r| r.is_match(text)) {
                return Err("invalid_pattern");
            }
        }
    }
    if let Some(n) = v.as_f64() {
        if s["minimum"].as_f64().is_some_and(|m| n < m)
            || s["maximum"].as_f64().is_some_and(|m| n > m)
        {
            return Err("number_out_of_bounds");
        }
    }
    if let Some(obj) = v.as_object() {
        if let Some(missing) = s["required"].as_array().and_then(|keys| {
            keys.iter().filter_map(Value::as_str).find(|k| !obj.contains_key(*k))
        }) {
            path.push_str(&format!(".{missing}"));
            return Err("missing_required_field");
        }
        for (k, val) in obj {
            if let Some(prop) = s["properties"].get(k) {
                let end = path.len();
                path.push_str(&format!(".{k}"));
                valid(prop, val, depth + 1, path)?;
                path.truncate(end);
            } else if s["additionalProperties"] == false {
                let mut chars = k.chars();
                let name: String = chars.by_ref().take(128).collect();
                let truncated = chars.next().is_some();
                if !truncated
                    && !name.is_empty()
                    && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    path.push('.');
                    path.push_str(&name);
                } else {
                    path.push_str(&format!("[{}", Value::String(name)));
                    if truncated {
                        path.push_str("...");
                    }
                    path.push(']');
                }
                return Err("unexpected_property");
            } else if s["additionalProperties"].is_object() {
                let end = path.len();
                path.push_str(&format!(".{k}"));
                valid(&s["additionalProperties"], val, depth + 1, path)?;
                path.truncate(end);
            }
        }
    }
    if let Some(a) = v.as_array() {
        let n = a.len() as u64;
        if s["minItems"].as_u64().is_some_and(|m| n < m)
            || s["maxItems"].as_u64().is_some_and(|m| n > m)
        {
            return Err("array_length");
        }
        for (i, item) in a.iter().enumerate() {
            if s["uniqueItems"] == true && a[..i].contains(item) {
                return Err("duplicate_item");
            }
            if let Some(schema) = s.get("items") {
                let end = path.len();
                path.push_str(&format!("[{i}]"));
                valid(schema, item, depth + 1, path)?;
                path.truncate(end);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(s: Value, v: Value) {
        assert!(validate(&s, &v).is_ok(), "{s} should accept {v}");
    }
    fn bad(s: Value, v: Value, reason: &str) {
        let e = validate(&s, &v).expect_err("should reject");
        assert_eq!(e.reason, reason, "{e}");
    }

    #[test]
    fn types() {
        ok(json!({"type":"string"}), json!("a"));
        bad(json!({"type":"string"}), json!(1), "wrong_type");
        ok(json!({"type":"integer"}), json!(3));
        bad(json!({"type":"integer"}), json!(1.5), "wrong_type");
        ok(json!({"type":"number"}), json!(1.5));
        ok(json!({"type":["string","null"]}), json!(null));
        bad(json!({"type":["string","null"]}), json!(true), "wrong_type");
        ok(json!({"type":"boolean"}), json!(false));
        ok(json!({"type":"array"}), json!([]));
        bad(json!({"type":"object"}), json!([]), "wrong_type");
    }
    #[test]
    fn const_enum() {
        ok(json!({"const":"a"}), json!("a"));
        bad(json!({"const":"a"}), json!("b"), "invalid_const");
        ok(json!({"enum":["a","b"]}), json!("b"));
        bad(json!({"enum":["a","b"]}), json!("c"), "invalid_enum");
    }
    #[test]
    fn strings() {
        let s = json!({"type":"string","minLength":2,"maxLength":3,"pattern":"^[a-z]+$"});
        ok(s.clone(), json!("ab"));
        bad(s.clone(), json!("a"), "string_length");
        bad(s.clone(), json!("abcd"), "string_length");
        bad(s, json!("A1"), "invalid_pattern");
    }
    #[test]
    fn numbers() {
        let s = json!({"minimum":1,"maximum":5});
        ok(s.clone(), json!(1));
        bad(s.clone(), json!(0), "number_out_of_bounds");
        bad(s, json!(6), "number_out_of_bounds");
    }
    #[test]
    fn objects() {
        let s = json!({"type":"object","properties":{"a":{"type":"string"}},"required":["a"],"additionalProperties":false});
        ok(s.clone(), json!({"a":"x"}));
        let e = validate(&s, &json!({})).unwrap_err();
        assert_eq!((e.field.as_str(), e.reason), ("arguments.a", "missing_required_field"));
        let e = validate(&s, &json!({"a":"x","b":1})).unwrap_err();
        assert_eq!((e.field.as_str(), e.reason), ("arguments.b", "unexpected_property"));
        let e = validate(&s, &json!({"a":1})).unwrap_err();
        assert_eq!((e.field.as_str(), e.reason), ("arguments.a", "wrong_type"));
        ok(json!({"properties":{}}), json!({"zzz":1}));
    }
    #[test]
    fn arrays() {
        let s = json!({"type":"array","minItems":1,"maxItems":2,"items":{"type":"integer"},"uniqueItems":true});
        ok(s.clone(), json!([1, 2]));
        bad(s.clone(), json!([]), "array_length");
        bad(s.clone(), json!([1, 2, 3]), "array_length");
        bad(s.clone(), json!([1, 1]), "duplicate_item");
        let e = validate(&s, &json!([1, "x"])).unwrap_err();
        assert_eq!((e.field.as_str(), e.reason), ("arguments[1]", "wrong_type"));
    }
    #[test]
    fn combinators() {
        ok(json!({"allOf":[{"type":"string"},{"minLength":2}]}), json!("ab"));
        bad(json!({"allOf":[{"type":"string"},{"minLength":2}]}), json!("a"), "string_length");
        ok(json!({"anyOf":[{"type":"string"},{"type":"integer"}]}), json!(1));
        bad(json!({"anyOf":[{"type":"string"},{"type":"integer"}]}), json!(true), "no_matching_alternative");
        ok(json!({"oneOf":[{"type":"string"},{"type":"integer"}]}), json!(1));
        bad(json!({"oneOf":[{"type":"number"},{"type":"integer"}]}), json!(1), "not_exactly_one_alternative");
        ok(json!({"not":{"type":"string"}}), json!(1));
        bad(json!({"not":{"type":"string"}}), json!("a"), "excluded_value");
    }
    #[test]
    fn if_then_else() {
        let s = json!({"if":{"properties":{"k":{"const":"a"}},"required":["k"]},"then":{"required":["x"]},"else":{"required":["y"]}});
        ok(s.clone(), json!({"k":"a","x":1}));
        bad(s.clone(), json!({"k":"a"}), "missing_required_field");
        ok(s.clone(), json!({"k":"b","y":1}));
        bad(s, json!({"k":"b"}), "missing_required_field");
    }
}
