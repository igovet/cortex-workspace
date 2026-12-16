use serde_json::{Map, Value};

#[derive(Debug, thiserror::Error)]
pub enum CatalogueError {
    #[error("invalid tools.json: {0}")]
    Invalid(String),
}

/// One advertised tool. `extra` carries title/annotations/_meta/outputSchema verbatim.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub extra: Map<String, Value>,
}

impl ToolDef {
    pub fn new(name: &str, description: &str, input_schema: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            extra: Map::new(),
        }
    }

    /// MCP `tools/list` entry.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), self.name.clone().into());
        for (k, v) in &self.extra {
            m.insert(k.clone(), v.clone());
        }
        m.insert("description".into(), self.description.clone().into());
        m.insert("inputSchema".into(), self.input_schema.clone());
        Value::Object(m)
    }

    /// Truncate the description to at most `max_chars` characters (ellipsis included).
    pub fn trim_description(&mut self, max_chars: usize) {
        if self.description.chars().count() > max_chars {
            let keep = max_chars.saturating_sub(1);
            let mut s: String = self.description.chars().take(keep).collect();
            s.push('…');
            self.description = s;
        }
    }
}

/// Shorten every description to `max_chars`.
pub fn trim_descriptions(tools: &mut [ToolDef], max_chars: usize) {
    for t in tools {
        t.trim_description(max_chars);
    }
}

/// Parsed `resources/tools.json`: `catalogues` maps keys to lists of tool ids into `tools`.
#[derive(Debug, Clone)]
pub struct Catalogue {
    catalogues: Map<String, Value>,
    tools: Map<String, Value>,
}

impl Catalogue {
    pub fn from_tools_json(text: &str) -> Result<Self, CatalogueError> {
        let v: Value =
            serde_json::from_str(text).map_err(|e| CatalogueError::Invalid(e.to_string()))?;
        let take = |k: &str| {
            v.get(k)
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| CatalogueError::Invalid(format!("missing object `{k}`")))
        };
        Ok(Self { catalogues: take("catalogues")?, tools: take("tools")? })
    }

    /// Catalogue key: `coordinator||` or `worker|<profile>|<stage>` (stage `review` or `execution`).
    pub fn key(role: &str, profile: Option<&str>, stage: Option<&str>) -> Option<String> {
        match role {
            "coordinator" => Some("coordinator||".into()),
            "worker" => Some(format!(
                "worker|{}|{}",
                profile?,
                if stage == Some("review") { "review" } else { "execution" }
            )),
            _ => None,
        }
    }

    /// Unknown role/profile fails closed (empty list).
    pub fn tools_for(&self, role: &str, profile: Option<&str>, stage: Option<&str>) -> Vec<ToolDef> {
        let Some(ids) = Self::key(role, profile, stage)
            .and_then(|k| self.catalogues.get(&k))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(Value::as_str)
            .filter_map(|id| self.tools.get(id))
            .filter_map(Self::parse_tool)
            .collect()
    }

    fn parse_tool(v: &Value) -> Option<ToolDef> {
        let o = v.as_object()?;
        let mut extra = o.clone();
        let name = extra.remove("name")?.as_str()?.to_owned();
        let description = extra.remove("description").and_then(|d| d.as_str().map(str::to_owned)).unwrap_or_default();
        let input_schema = extra.remove("inputSchema").unwrap_or_else(|| serde_json::json!({"type":"object"}));
        Some(ToolDef { name, description, input_schema, extra })
    }
}
