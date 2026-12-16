//! Drafts, reports, skills and tool discovery.
use super::coordinator::report_json;
use super::*;
use crate::util::char_page;

const PAGE: usize = 12_000;

fn marker(id: &str) -> String {
    format!("<!-- cortex-draft:{id} -->")
}
fn safe_id(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
fn first_sentence(d: &str) -> String {
    let s = match d.find(". ") {
        Some(i) => &d[..=i],
        None => d,
    };
    s.chars().take(160).collect()
}

impl<S: Ports> CortexTools<S> {
    pub(super) fn create_draft(&self, a: &Value) -> R {
        let template = req_str(a, "template")?;
        let body = self.cfg.resources.report_template(template).map_err(|e| io_err("template", e))?;
        let id = ReportId::generate().to_string();
        let first = marker(&id);
        let markdown = format!("{first}\n{body}");
        ReportStore::save_draft(&*self.store, self.at(), &id, &markdown).map_err(port)?;
        let placeholders: Vec<&str> = body.lines().filter(|l| l.trim_start().starts_with("<!--")).collect();
        Ok(ToolOutput::text(format!("Draft {id} created. Keep the first line `{first}`, replace the placeholder comments, then draft_write and write_report.\n\n{markdown}"))
            .with_structured(json!({"draft_id": id, "required_first_line": first, "replaceable_markers": placeholders, "markdown": markdown})))
    }

    fn draft(&self, a: &Value) -> Result<(String, String), ToolError> {
        let id = req_str(a, "draft_id")?;
        let md = ReportStore::get_draft(&*self.store, self.at(), id).map_err(port)?.ok_or_else(|| refused("not_found", format!("draft {id}")))?;
        Ok((id.to_string(), md))
    }

    pub(super) fn read_draft(&self, a: &Value) -> R {
        let (id, md) = self.draft(a)?;
        let start = str_arg(a, "cursor").and_then(|c| c.parse().ok()).unwrap_or(0);
        let limit = u64_arg(a, "limit").unwrap_or(4000) as usize;
        let (page, next) = char_page(&md, start, limit);
        Ok(ToolOutput::text(page.clone()).with_structured(json!({"draft_id": id, "content": page, "next_cursor": next.map(|n| n.to_string())})))
    }

    pub(super) fn draft_write(&self, a: &Value) -> R {
        let (id, _) = self.draft(a)?;
        let content = req_str(a, "content")?;
        let first = marker(&id);
        if content.lines().next() != Some(first.as_str()) {
            return Err(refused("draft_marker_missing", format!("the first line must stay `{first}`")));
        }
        ReportStore::save_draft(&*self.store, self.at(), &id, content).map_err(port)?;
        Ok(ToolOutput::text(format!("Draft {id} saved ({} chars).", content.chars().count())))
    }

    pub(super) fn write_report(&self, ch: &Channel, a: &Value) -> R {
        let (id, md) = self.draft(a)?;
        let body = md.split_once('\n').map_or("", |(_, rest)| rest);
        let (meta, ev) = ReportMeta::publish(ch.node().cloned(), req_str(a, "title")?, req_str(a, "summary")?).map_err(dom)?;
        ReportStore::publish(&*self.store, self.at(), &meta, body).map_err(port)?;
        self.log(&ev)?;
        Ok(ToolOutput::text(format!("Report {} published from draft {id}.", meta.id())).with_structured(json!({"report_id": meta.id().as_str()})))
    }

    pub(super) fn list_reports(&self) -> R {
        let reports: Vec<Value> = ReportStore::list(&*self.store, self.at()).map_err(port)?.iter().map(report_json).collect();
        let text = reports.iter().map(|r| format!("{} {} -- {}", r["id"].as_str().unwrap_or(""), r["title"].as_str().unwrap_or(""), r["summary"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n");
        Ok(ToolOutput::text(if text.is_empty() { "No reports yet.".into() } else { text }).with_structured(json!({"reports": reports})))
    }

    pub(super) fn read_report(&self, a: &Value) -> R {
        let Some(id) = str_arg(a, "report_id") else { return self.list_reports() };
        let rid = ReportId::parse(id).map_err(|_| refused("not_found", format!("report {id}")))?;
        let (meta, md) = ReportStore::get(&*self.store, self.at(), &rid).map_err(port)?.ok_or_else(|| refused("not_found", format!("report {id}")))?;
        let start = u64_arg(a, "start").or_else(|| str_arg(a, "cursor").and_then(|c| c.parse().ok())).unwrap_or(0) as usize;
        let limit = u64_arg(a, "limit").map_or(PAGE, |l| l as usize);
        let (page, next) = char_page(&md, start, limit);
        Ok(ToolOutput::text(page.clone()).with_structured(json!({
            "report_id": id, "title": meta.title(), "summary": meta.summary(), "node": meta.node().map(|n| n.as_str()),
            "content": page, "start": start, "next_start": next, "total_chars": md.chars().count(),
        })))
    }

    fn skill_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .cfg
            .resources
            .dirs()
            .iter()
            .filter_map(|d| std::fs::read_dir(d.join("skills")).ok())
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join("SKILL.md").is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    pub(super) fn read_skill(&self, a: &Value) -> R {
        let id = req_str(a, "skill")?;
        let found = if safe_id(id) { self.cfg.resources.skill(id).ok().filter(|s| !s.trim().is_empty()) } else { None };
        match found {
            Some(body) => Ok(ToolOutput::text(body)),
            None => Err(refused("skill_unavailable", format!("unknown skill `{id}`; accepted ids: {}", self.skill_ids().join(", ")))),
        }
    }

    pub(super) fn tools_discover(&self, a: &Value) -> R {
        if let Some(name) = str_arg(a, "name") {
            let def = self.cfg.offered.iter().find(|t| t.name == name).ok_or_else(|| refused("not_found", format!("{name} is not offered on this channel")))?;
            return Ok(ToolOutput::text(def.description.clone()).with_structured(json!({"tool": def.to_json()})));
        }
        let start = str_arg(a, "cursor").and_then(|c| c.parse::<usize>().ok()).unwrap_or(0);
        let limit = u64_arg(a, "limit").unwrap_or(50) as usize;
        let page: Vec<Value> = self.cfg.offered.iter().skip(start).take(limit).map(|t| json!({"name": t.name, "description": first_sentence(&t.description)})).collect();
        let next = (start + limit < self.cfg.offered.len()).then(|| (start + limit).to_string());
        let text = page.iter().map(|t| format!("{}: {}", t["name"].as_str().unwrap_or(""), t["description"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n");
        Ok(ToolOutput::text(text).with_structured(json!({"tools": page, "next_cursor": next})))
    }
}
