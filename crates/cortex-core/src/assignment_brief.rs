//! What the runtime hands a worker with its assignment, and the report structure it
//! checks on the way back.
//!
//! The runtime, never the model, chooses the report template: the profile's
//! `report_template` (`profiles.json`) for an execution assignment, and for a review
//! the reviewer's `general` template with the three review sections the review
//! packet and the verdict need. The brief carries that skeleton (every `##` heading
//! in order, one line on what belongs under it, and whether it is required);
//! `result_submit` checks only that the required headings are present.
//!
//! Heading match is by the exact English heading text, tolerant to letter case and
//! white space, at Markdown level two (`## `), outside fenced code. Content quality
//! is never judged here.
use crate::CoreResult;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Structural refusals one attempt may receive before its report is accepted as is,
/// marked [`STRUCTURE_INCOMPLETE`], so the worker's result is never lost.
pub const STRUCTURE_REFUSALS: i64 = 2;
/// Marker recorded on a result whose report was accepted without every required section.
pub const STRUCTURE_INCOMPLETE: &str = "REPORT_STRUCTURE_INCOMPLETE";
/// The refusal code naming missing required sections.
pub const SECTIONS_MISSING: &str = "report_sections_missing";
/// `read_report` page size, in characters.
pub const PAGE_CHARACTERS: i64 = crate::store::documents::REPORT_PAGE_CHARS as i64;
/// Owner messages carried in a brief, newest kept; each text bounded below.
const OWNER_MESSAGES: usize = 10;
/// Newest owner messages delivered whole; older ones are ids with a one-line summary.
const RECENT_MESSAGES: usize = 3;
const SHORT_MESSAGE_CHARS: usize = 240;
const SUMMARY_CHARS: usize = 120;
const MESSAGE_CHARS: usize = 1500;
const DENIAL_CHARS: usize = 1500;
/// Bound exact owner decisions in the worker brief. Entries are never partially copied.
const OWNER_DECISION_BRIEF_CHARS: usize = 2500;

/// One `##` section of a report structure.
pub struct Section {
    pub heading: &'static str,
    pub holds: &'static str,
    pub required: bool,
}
const fn s(heading: &'static str, holds: &'static str, required: bool) -> Section {
    Section {
        heading,
        holds,
        required,
    }
}

const GENERAL: &[Section] = &[
    s(
        "Evidence and work",
        "What you did and observed, with the exact paths read or changed.",
        true,
    ),
    s(
        "Verification",
        "Each check run with its command, cwd and outcome; checks not run.",
        true,
    ),
    s(
        "Risks and remaining work",
        "What is not verified and why, risks and next steps.",
        true,
    ),
];
const IMPLEMENTATION: &[Section] = &[
    s(
        "Inputs consumed",
        "Predecessor reports, requirements and constraints you used.",
        false,
    ),
    s(
        "Changes",
        "Every changed path and what changed in behaviour, data or interface.",
        true,
    ),
    s(
        "Verification",
        "Each check run with its command, cwd and outcome.",
        true,
    ),
    s(
        "Evidence links and delivery state",
        "Related reports and artifacts; what is delivered.",
        false,
    ),
    s(
        "Risks and remaining work",
        "What is not verified and why, risks and follow-up.",
        true,
    ),
];
const INVESTIGATION: &[Section] = &[
    s(
        "Question and scope",
        "The question answered and the scope examined.",
        false,
    ),
    s(
        "Evidence examined",
        "The exact sources, paths and commands examined.",
        true,
    ),
    s(
        "Findings",
        "The conclusions, each tied to its evidence.",
        true,
    ),
    s(
        "Implications",
        "What the findings mean for the work.",
        false,
    ),
    s(
        "Gaps and next steps",
        "What is not verified and why, and what to do next.",
        true,
    ),
];
const VERIFICATION: &[Section] = &[
    s(
        "Scope and expected behavior",
        "What was verified and the expected behaviour.",
        false,
    ),
    s(
        "Executed checks",
        "Each check run with its command, cwd and outcome.",
        true,
    ),
    s(
        "Evidence links and delivery state",
        "Related reports and artifacts.",
        false,
    ),
    s(
        "Failures and gaps",
        "Failures, and what is not verified and why.",
        true,
    ),
    s("Assessment", "The conclusion the evidence supports.", true),
];
const PLANNING: &[Section] = &[
    s(
        "Requirements and constraints",
        "The requirements and constraints the plan meets.",
        false,
    ),
    s(
        "Evidence reviewed",
        "The exact sources and paths reviewed.",
        true,
    ),
    s(
        "Proposed work graph",
        "The proposed design or work, with the paths it touches.",
        true,
    ),
    s(
        "Verification strategy",
        "How the result can be checked.",
        false,
    ),
    s(
        "Risks and open questions",
        "What is not verified and why, risks and open questions.",
        true,
    ),
];
const DOCUMENTATION: &[Section] = &[
    s(
        "Verified source behavior",
        "The source behaviour the documentation states.",
        false,
    ),
    s(
        "Documentation changes",
        "Every changed documentation path and what changed.",
        true,
    ),
    s(
        "Validation",
        "Each check run (links, commands) with its outcome.",
        true,
    ),
    s(
        "Limits and follow-up",
        "What is not verified and why, and follow-up.",
        true,
    ),
];
const SYNTHESIS: &[Section] = &[
    s(
        "Requirements and delivered results",
        "Each requirement and what was delivered.",
        true,
    ),
    s(
        "Evidence and verification",
        "The checks and evidence behind the results.",
        true,
    ),
    s(
        "Changes and documentation",
        "The changed paths and documentation.",
        false,
    ),
    s(
        "Risks and unresolved items",
        "What is not verified and why.",
        true,
    ),
];
/// A review: the verdict, its findings and its coverage, then the general sections.
const REVIEW: &[Section] = &[
    s(
        "Verdict",
        "APPROVE, REQUEST_CHANGES, BLOCK or INCOMPLETE (the verdict field) and why.",
        true,
    ),
    s(
        "Findings",
        "Each confirmed problem with its node, files and fix, or None.",
        true,
    ),
    s(
        "Coverage",
        "What you reviewed (files, reports, checks) and what you did not cover and why.",
        true,
    ),
    s(
        "Verification",
        "Each check run with its command, cwd and outcome.",
        false,
    ),
    s(
        "Risks and remaining work",
        "Residual risk and next steps.",
        false,
    ),
];

fn profiles() -> &'static BTreeMap<String, String> {
    static DATA: std::sync::OnceLock<BTreeMap<String, String>> = std::sync::OnceLock::new();
    DATA.get_or_init(|| {
        let doc: Value =
            serde_json::from_str(include_str!("../../../profiles.json")).unwrap_or(Value::Null);
        let mut templates: BTreeMap<String, String> = doc["profiles"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some((
                    format!("worker-{}", p["name"].as_str()?.replace('_', "-")),
                    p["report_template"].as_str()?.to_owned(),
                ))
            })
            .collect();
        if let Some(legacy) = doc["legacy_report_templates"].as_object() {
            templates.extend(legacy.iter().filter_map(|(role, template)| {
                Some((role.clone(), template.as_str()?.to_owned()))
            }));
        }
        templates
    })
}

/// The report template the runtime selects for a worker profile and stage.
pub fn template_for(profile: &str, stage: &str) -> &'static str {
    if stage == "review" {
        return "general";
    }
    let name = format!("worker-{}", profile.trim_start_matches("worker-"));
    match profiles().get(&name).map(String::as_str) {
        Some("implementation") => "implementation",
        Some("investigation") => "investigation",
        Some("verification") => "verification",
        Some("planning") => "planning",
        Some("documentation") => "documentation",
        Some("synthesis") => "synthesis",
        _ => "general",
    }
}

/// The section structure of `template` at `stage`.
pub fn sections(template: &str, stage: &str) -> &'static [Section] {
    if stage == "review" {
        return REVIEW;
    }
    match template {
        "implementation" => IMPLEMENTATION,
        "investigation" => INVESTIGATION,
        "verification" => VERIFICATION,
        "planning" => PLANNING,
        "documentation" => DOCUMENTATION,
        "synthesis" => SYNTHESIS,
        _ => GENERAL,
    }
}

/// The brief's report object: template, opening and every section in order.
pub fn skeleton(profile: &str, stage: &str) -> Value {
    let template = template_for(profile, stage);
    json!({"template":template,
        "opening":"Start with the title and a short decision brief: conclusion, evidence, checks, limits, next action.",
        "sections":sections(template, stage).iter().map(|s| json!({"heading":format!("## {}",s.heading),
            "holds":s.holds,"required":s.required})).collect::<Vec<_>>()})
}

fn normal(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The level-two headings of a Markdown text outside fenced code, normalized.
fn headings(report: &str) -> Vec<String> {
    let mut fenced: Option<&str> = None;
    let mut out = Vec::new();
    for line in report.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        for fence in ["```", "~~~"] {
            if indent <= 3 && trimmed.starts_with(fence) {
                fenced = match fenced {
                    None => Some(fence),
                    Some(open) if open == fence => None,
                    other => other,
                };
            }
        }
        if fenced.is_some() || indent > 3 {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("##") {
            if rest.starts_with(char::is_whitespace) {
                out.push(normal(rest.trim().trim_end_matches('#')));
            }
        }
    }
    out
}

/// The required `## ` headings of the structure that `report` lacks, in order.
pub fn missing_sections(report: &str, profile: &str, stage: &str) -> Vec<String> {
    let present = headings(report);
    sections(template_for(profile, stage), stage)
        .iter()
        .filter(|s| s.required && !present.contains(&normal(s.heading)))
        .map(|s| format!("## {}", s.heading))
        .collect()
}

/// Whether `report` still contains a report template's guidance comment line.
/// Other HTML comments are ordinary report content.
pub fn guidance_remaining(report: &str) -> bool {
    [
        include_str!("../../../report-templates/general.md"),
        include_str!("../../../report-templates/implementation.md"),
        include_str!("../../../report-templates/investigation.md"),
        include_str!("../../../report-templates/verification.md"),
        include_str!("../../../report-templates/documentation.md"),
        include_str!("../../../report-templates/planning.md"),
        include_str!("../../../report-templates/synthesis.md"),
    ]
    .iter()
    .flat_map(|t| t.lines())
    .any(|line| line.starts_with("<!--") && line.ends_with("-->") && report.contains(line))
}

fn bounded(text: &str, cap: usize) -> Value {
    if text.chars().count() <= cap {
        return json!(text);
    }
    json!({"preview":text.chars().take(cap).collect::<String>(),"size_chars":text.chars().count(),
        "sha256":crate::digest(text.as_bytes())})
}

/// One report a worker should read: identity, role, title, size and page count.
fn report_entry(
    db: &Connection,
    task: &str,
    report: &str,
    node: Option<&str>,
    role: Option<&str>,
) -> CoreResult<Value> {
    let row: Option<(String, i64, String)> = db
        .query_row(
            "SELECT e.title,e.size_bytes,e.digest FROM reports r JOIN editions e ON e.report_id=r.id
             WHERE r.task_id=? AND r.id=? ORDER BY e.sequence DESC LIMIT 1",
            (task, report),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let mut entry = json!({"report_id":report});
    if let Some(node) = node {
        entry["node"] = json!(node);
    }
    if let Some(role) = role {
        entry["role"] = json!(role.trim_start_matches("worker-"));
    }
    match row {
        Some((title, bytes, sha256)) => {
            entry["title"] = bounded(&title, 200);
            entry["sha256"] = json!(sha256);
            entry["size_bytes"] = json!(bytes);
            entry["pages_at_most"] =
                json!(((bytes + PAGE_CHARACTERS - 1) / PAGE_CHARACTERS).max(1));
        }
        None => entry["availability"] = json!("unavailable"),
    }
    Ok(entry)
}

/// Reports the assignment of `node` (current revision) builds on: each dependency's
/// report, and for the runtime-inserted consultation every report its packet names.
pub fn predecessor_reports(db: &Connection, task: &str, node: &str) -> CoreResult<Vec<Value>> {
    let revision: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let mut out = Vec::new();
    if node == "_consultation" {
        let packet: Option<String> = db
            .query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='CONSULTATION_REQUIRED'
                 AND json_extract(payload_json,'$.revision')=? ORDER BY id DESC LIMIT 1",
                (task, revision),
                |r| r.get(0),
            )
            .optional()?;
        let packet: Value = packet
            .map(|p| serde_json::from_str(&p))
            .transpose()?
            .unwrap_or(Value::Null);
        for item in packet["dependency_reports"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(id) = item["report_id"].as_str() {
                let origin: Option<(String, String)> = db
                    .query_row(
                        "SELECT node_id,role FROM runtime_nodes WHERE task_id=? AND json_extract(result_json,'$.report_ref')=? ORDER BY revision DESC LIMIT 1",
                        (task, id),
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                out.push(report_entry(
                    db,
                    task,
                    id,
                    origin.as_ref().map(|o| o.0.as_str()),
                    origin.as_ref().map(|o| o.1.as_str()),
                )?);
            }
        }
        return Ok(out);
    }
    let deps: Option<String> = db
        .query_row(
            "SELECT dependencies_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task, revision, node),
            |r| r.get(0),
        )
        .optional()?;
    let deps: Vec<String> = deps
        .map(|d| serde_json::from_str(&d))
        .transpose()?
        .unwrap_or_default();
    for source in std::iter::once(node).chain(deps.iter().map(String::as_str)) {
        let Some(resume) =
            crate::lifecycle::review::evidence_continuation(db, task, revision, source)?
        else {
            continue;
        };
        if let Some(report) = resume["previous_report"].as_str() {
            out.push(report_entry(db, task, report, Some(source), None)?);
        }
        if source == node {
            if let Some(report) = resume["review_report"].as_str() {
                out.push(report_entry(
                    db,
                    task,
                    report,
                    resume["review"].as_str(),
                    None,
                )?);
            }
        }
    }
    for dep in deps {
        let row: Option<(String, Option<String>, Option<String>)> = db
            .query_row(
                "SELECT role,json_extract(result_json,'$.report_ref'),json_extract(result_json,'$.report_structure.status')
                 FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                (task, revision, &dep),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((role, Some(report), marker)) = row else {
            continue;
        };
        let mut entry = report_entry(db, task, &report, Some(&dep), Some(&role))?;
        if let Some(marker) = marker {
            entry["report_structure"] = json!(marker);
        }
        out.push(entry);
    }
    Ok(out)
}

/// Predecessor digests one brief carries, files and limits listed per digest.
const DIGEST_NODES: usize = 8;
const DIGEST_FILES: usize = 20;
const DIGEST_LIMITS: usize = 6;
const DIGEST_SUMMARY: usize = 1200;

/// Bounded digest of every completed direct predecessor of `node`: what it
/// reported, which files it changed and what stayed open, with the report to
/// read on demand. Built from retained runtime records only; a predecessor
/// that has not completed contributes nothing.
pub fn predecessor_digest(db: &Connection, task: &str, node: &str) -> CoreResult<Vec<Value>> {
    let revision: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let deps: Option<String> = db
        .query_row(
            "SELECT dependencies_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task, revision, node),
            |r| r.get(0),
        )
        .optional()?;
    let deps: Vec<String> = deps
        .map(|d| serde_json::from_str(&d))
        .transpose()?
        .unwrap_or_default();
    let mut out = Vec::new();
    for dep in deps.iter().take(DIGEST_NODES) {
        let row: Option<(String, Option<String>, Option<String>)> = db
            .query_row(
                "SELECT role,assignment_ref,result_json FROM runtime_nodes
                 WHERE task_id=? AND revision=? AND node_id=? AND stage='execution' AND status='completed'",
                (task, revision, dep),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((role, assignment, Some(result))) = row else {
            continue;
        };
        let result: Value = serde_json::from_str(&result)?;
        let mut entry = json!({"node":dep,"role":role.trim_start_matches("worker-"),
            "outcome":result["assignment_outcome"].as_str().unwrap_or("completed")});
        if let Some(summary) = result["summary"].as_str() {
            entry["summary"] = bounded(summary, DIGEST_SUMMARY);
        }
        if let Some(report) = result["report_ref"].as_str() {
            entry["report"] = json!({"report_id":report,"read_with":"read_report"});
        }
        let changed = assignment
            .as_deref()
            .map(|a| crate::lifecycle::reconciliation::outcome_changes(db, task, a))
            .transpose()?
            .flatten();
        entry["changed_files"] = match changed {
            Some(paths) => json!({"paths":paths.iter().take(DIGEST_FILES).collect::<Vec<_>>(),
                "total":paths.len(),
                "line_stats":"not recorded by the runtime; run git diff --stat on these paths when counts matter"}),
            None => {
                json!({"unavailable":"the runtime could not list this node's changes completely; use its report"})
            }
        };
        let open: Vec<Value> = result["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["outcome"].as_str().is_some_and(|o| o != "passed"))
            .take(DIGEST_LIMITS)
            .map(|c| json!({"name":bounded(c["name"].as_str().unwrap_or_default(), 160),
                "outcome":c["outcome"],"detail":c["blocker"].as_str().or(c["detail"].as_str()).map(|t| bounded(t, 300))}))
            .collect();
        entry["open_limits"] = json!(open);
        out.push(entry);
    }
    Ok(out)
}

/// Optional reports a review brief lists, newest first; the rest are counted.
pub const OPTIONAL_REVIEW_REPORTS: usize = 24;
/// How a reviewer uses the split, carried in its review packet.
pub const REVIEW_READING_RULE: &str = "Read every predecessor_reports entry from its beginning with direct read_report calls. Follow each next_cursor through the final page. The first read_capsule review_coverage page shows outstanding reports and their saved continuation cursors. optional_reports are context. unavailable_reports cannot be read and are not required.";

pub fn review_reports_for_assignment(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Value> {
    let node: Option<String> = db
        .query_row(
            "SELECT n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?;
    node.map(|node| {
        let changed: Option<String> = db
            .query_row(
                "SELECT json_extract(payload_json,'$.packet.previous_review.changed_inputs')
             FROM runtime_events WHERE task_id=? AND type='REVIEW_PACKET' AND actor='runtime'
               AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
                (task, assignment),
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let changed: Value = serde_json::from_str(changed.as_deref().unwrap_or("null"))?;
        review_reports_for_inputs(db, task, &node, &changed)
    })
    .transpose()
    .map(Option::unwrap_or_default)
}

/// The predecessor reports of review node `review` (current revision), bounded to
/// what that review judges.
///
/// `required` includes the work of this review's round: after a
/// completed review of the same revision, the fixes scheduled since (every one,
/// with or without writes) and that review's own report, so its findings are
/// neither re-raised nor lost; for the first review of a revision, the work nodes
/// whose writes or changes the runtime recorded (all of the round's work when none
/// recorded any). Only nodes the review depends on count. `optional` lists every
/// other report it builds on (earlier rounds, work without recorded writes) and the
/// reports of earlier plans, newest first and at most [`OPTIONAL_REVIEW_REPORTS`];
/// `optional_more` counts the rest. A required report without a published edition
/// is moved to `unavailable` and never required.
pub fn review_reports(db: &Connection, task: &str, review: &str) -> CoreResult<Value> {
    review_reports_for_inputs(db, task, review, &Value::Null)
}

/// A repaired input makes its consumers' reports part of the current round,
/// including a check-only consumer with no writes. Use the same selection for
/// the issued packet and for the channel's immutable page receipts.
pub(crate) fn review_reports_for_inputs(
    db: &Connection,
    task: &str,
    review: &str,
    changed: &Value,
) -> CoreResult<Value> {
    let revision: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let own: Option<(i64, String)> = db
        .query_row(
            "SELECT rowid,dependencies_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task, revision, review),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (own_row, deps) = own.unwrap_or((i64::MAX, "[]".into()));
    let deps: std::collections::BTreeSet<String> = serde_json::from_str::<Vec<String>>(&deps)?
        .into_iter()
        .collect();
    struct Node {
        row: i64,
        id: String,
        role: String,
        stage: String,
        report: String,
        marker: Option<String>,
        wrote: bool,
        typed_output: bool,
        pending_replacement: bool,
        continued_after: Option<String>,
    }
    let nodes: Vec<Node> = db
        .prepare(
            "SELECT n.rowid,n.node_id,n.role,n.stage,json_extract(n.result_json,'$.report_ref'),
                json_extract(n.result_json,'$.report_structure.status'),
                EXISTS(SELECT 1 FROM runtime_events e JOIN trusted_channels c ON c.task_id=e.task_id
                  AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
                  WHERE e.task_id=n.task_id AND e.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
                  AND c.assignment_id=n.assignment_ref),
                EXISTS(SELECT 1 FROM reports r JOIN editions d ON d.report_id=r.id
                  JOIN report_provenance p ON p.edition_sequence=d.sequence JOIN json_each(p.artifacts) a
                  WHERE r.task_id=n.task_id AND r.id=json_extract(n.result_json,'$.report_ref')
                    AND json_extract(a.value,'$.kind') IN ('json','markdown')),
                EXISTS(SELECT 1 FROM json_each(n.result_json,'$.checks') c
                  WHERE json_extract(c.value,'$.replacement_review.status')='pending'),
                (SELECT json_extract(e.payload_json,'$.review') FROM runtime_events e
                 WHERE e.task_id=n.task_id AND e.type='REVIEW_EVIDENCE_RETURNED' AND e.actor='runtime'
                   AND json_extract(e.payload_json,'$.revision')=n.revision
                   AND json_extract(e.payload_json,'$.node')=n.node_id ORDER BY e.id DESC LIMIT 1)
             FROM runtime_nodes n WHERE n.task_id=? AND n.revision=? AND n.rowid!=?
             AND json_type(n.result_json,'$.report_ref')='text' ORDER BY n.rowid",
        )?
        .query_map((task, revision, own_row), |r| {
            Ok(Node {
                row: r.get(0)?,
                id: r.get(1)?,
                role: r.get(2)?,
                stage: r.get(3)?,
                report: r.get(4)?,
                marker: r.get(5)?,
                wrote: r.get(6)?,
                typed_output: r.get(7)?,
                pending_replacement: r.get(8)?,
                continued_after: r.get(9)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|n| deps.contains(&n.id))
        .collect();
    let previous = nodes
        .iter()
        .filter(|n| {
            n.stage == "review"
                && n.row < own_row
                && !crate::lifecycle::sprint_planning::is_plan_review(&n.id)
        })
        .max_by_key(|n| n.row);
    let after = previous.map_or(i64::MIN, |p| p.row);
    let round: Vec<&Node> = nodes
        .iter()
        .filter(|n| {
            n.stage == "execution"
                && (n.row > after
                    || previous
                        .is_some_and(|p| n.continued_after.as_deref() == Some(p.id.as_str())))
        })
        .collect();
    let active_plan = crate::lifecycle::plan::plan_in_force(db, task)?.unwrap_or(Value::Null);
    let retained = &active_plan[crate::lifecycle::plan::recovery_execution::KEY];
    let mut chosen: Vec<&Node> = if previous.is_some() || !round.iter().any(|n| n.wrote) {
        round.clone()
    } else {
        round
            .iter()
            .copied()
            .filter(|n| n.wrote || n.pending_replacement || retained.get(&n.id).is_some())
            .collect()
    };
    chosen.extend(previous);
    for node in &nodes {
        if node.stage == "execution"
            && (node.typed_output || changed.get(&node.id).is_some())
            && !chosen.iter().any(|n| n.row == node.row)
        {
            chosen.push(node);
        }
    }
    let entry = |n: &Node, revision: Option<i64>| -> CoreResult<Value> {
        let mut e = report_entry(db, task, &n.report, Some(&n.id), Some(&n.role))?;
        e["page_characters"] = json!(PAGE_CHARACTERS);
        if let Some(marker) = &n.marker {
            e["report_structure"] = json!(marker);
        }
        if let Some(revision) = revision {
            e["revision"] = json!(revision);
        }
        Ok(e)
    };
    let mut seen = std::collections::BTreeSet::new();
    let (mut required, mut unavailable) = (Vec::new(), Vec::new());
    for n in nodes
        .iter()
        .filter(|n| chosen.iter().any(|c| c.row == n.row))
    {
        if !seen.insert(n.report.clone()) {
            continue;
        }
        let e = entry(n, None)?;
        if e["availability"] == "unavailable" {
            unavailable.push(e);
        } else {
            required.push(e);
        }
    }
    let mut optional = Vec::new();
    let mut more = 0usize;
    // The follow-up supplies observations alongside the original result. In
    // particular, any typed output the original still owns stays required.
    let mut retained = db.prepare(
        "SELECT json_extract(e.payload_json,'$.node'),json_extract(e.payload_json,'$.previous_report'),
                EXISTS(SELECT 1 FROM editions d JOIN report_provenance p ON p.edition_sequence=d.sequence
                  JOIN json_each(p.artifacts) a
                  WHERE d.report_id=json_extract(e.payload_json,'$.previous_report')
                    AND d.digest=json_extract(e.payload_json,'$.previous_result.report_digest')
                    AND json_extract(a.value,'$.kind') IN ('json','markdown'))
                  OR EXISTS(SELECT 1 FROM json_each(e.payload_json,'$.previous_result.checks') c
                      WHERE json_extract(c.value,'$.replacement_review.status')='pending')
         FROM runtime_events e WHERE e.task_id=? AND e.type='REVIEW_EVIDENCE_RETURNED' AND e.actor='runtime'
           AND json_extract(e.payload_json,'$.revision')=?
           AND json_type(e.payload_json,'$.previous_report')='text' ORDER BY e.id DESC",
    )?;
    for row in retained.query_map((task, revision), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, bool>(2)?,
        ))
    })? {
        let (node, report, must_read) = row?;
        if !deps.contains(&node) || !seen.insert(report.clone()) {
            continue;
        }
        let mut entry = report_entry(db, task, &report, Some(&node), None)?;
        entry["page_characters"] = json!(PAGE_CHARACTERS);
        if must_read && entry["availability"] == "unavailable" {
            unavailable.push(entry);
        } else if must_read {
            required.push(entry);
        } else if optional.len() < OPTIONAL_REVIEW_REPORTS {
            entry["why_optional"] = json!("continued_result");
            optional.push(entry);
        } else {
            more += 1;
        }
    }
    for n in nodes.iter().rev() {
        if !seen.insert(n.report.clone()) {
            continue;
        }
        if optional.len() >= OPTIONAL_REVIEW_REPORTS {
            more += 1;
            continue;
        }
        let mut e = entry(n, None)?;
        e["why_optional"] = json!(if n.row < after {
            "earlier_round"
        } else {
            "no_recorded_writes"
        });
        optional.push(e);
    }
    // Earlier plans: bounded read, newest first; the remainder is only counted.
    let earlier: Vec<Node> = db
        .prepare(
            "SELECT revision,node_id,role,stage,json_extract(result_json,'$.report_ref'),
                json_extract(result_json,'$.report_structure.status')
             FROM runtime_nodes WHERE task_id=? AND revision<?
             AND json_type(result_json,'$.report_ref')='text' ORDER BY revision DESC,rowid DESC LIMIT ?",
        )?
        .query_map(
            (task, revision, (OPTIONAL_REVIEW_REPORTS * 2) as i64),
            |r| {
                Ok(Node {
                    row: r.get(0)?,
                    id: r.get(1)?,
                    role: r.get(2)?,
                    stage: r.get(3)?,
                    report: r.get(4)?,
                    marker: r.get(5)?,
                    wrote: false,
                    typed_output: false,
                    pending_replacement: false,
                    continued_after: None,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let earlier_total: i64 = db.query_row(
        "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND revision<? AND json_type(result_json,'$.report_ref')='text'",
        (task, revision),
        |r| r.get(0),
    )?;
    let mut counted = 0i64;
    for n in &earlier {
        counted += 1;
        if !seen.insert(n.report.clone()) {
            continue;
        }
        if optional.len() >= OPTIONAL_REVIEW_REPORTS {
            more += 1;
            continue;
        }
        let mut e = entry(n, Some(n.row))?;
        e["why_optional"] = json!("earlier_plan");
        optional.push(e);
    }
    more += (earlier_total - counted).max(0) as usize;
    let mut out = json!({"required":required,"optional":optional,"unavailable":unavailable});
    if more > 0 {
        out["optional_more"] = json!(more);
    }
    Ok(out)
}

/// The owner's constraints in force: the owner's messages to this task (newest kept,
/// each text bounded with its size and sha256), the write denials and the access mode.
pub fn constraints(db: &Connection, task: &str) -> CoreResult<Value> {
    let rows = db
        .prepare(
            "SELECT id,json_extract(payload_json,'$.text') FROM runtime_events WHERE task_id=? AND type='USER_STEERING'
             AND json_type(payload_json,'$.text')='text' ORDER BY id DESC LIMIT ?",
        )?
        .query_map((task, OWNER_MESSAGES as i64 + 1), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let more = rows.len() > OWNER_MESSAGES;
    // The newest messages are delivered whole; an older long one is listed by id with
    // a one-line summary and stays readable through read_source `steering:<id>:constraint`.
    let kept: Vec<&(i64, String)> = rows.iter().take(OWNER_MESSAGES).collect();
    let messages: Vec<Value> = kept
        .iter()
        .take(RECENT_MESSAGES)
        .rev()
        .map(|(id, text)| json!({"event_id":id,"text":bounded(text, MESSAGE_CHARS)}))
        .collect();
    let earlier: Vec<Value> = kept
        .iter()
        .skip(RECENT_MESSAGES)
        .rev()
        .map(|(id, text)| {
            if text.chars().count() <= SHORT_MESSAGE_CHARS {
                json!({"event_id":id,"text":text})
            } else {
                json!({"event_id":id,"summary":text.chars().take(SUMMARY_CHARS).collect::<String>(),
                    "size_chars":text.chars().count()})
            }
        })
        .collect();
    let all = crate::lifecycle::steering::denials(db, task)?;
    let mut paths = Vec::new();
    let mut used = 0;
    for path in &all {
        used += path.chars().count() + 4;
        if used > DENIAL_CHARS {
            break;
        }
        paths.push(path.clone());
    }
    let mut value = json!({"owner_messages":messages,
        "write_denials":{"paths":paths,"complete":paths.len()==all.len(),"total":all.len()},
        "access_mode":crate::access::current(db, task)?});
    let decisions = crate::recovery_context::owner_answers(db, task)?;
    let total = decisions.len();
    let mut retained = Vec::new();
    let mut used = 0;
    for answer in decisions.into_iter().filter(|a| a.delivered_completely()) {
        let mut decision = serde_json::to_value(answer)?;
        decision["complete"] = json!(true);
        let chars = decision.to_string().chars().count();
        if used + chars > OWNER_DECISION_BRIEF_CHARS {
            continue;
        }
        used += chars;
        retained.push(decision);
    }
    if !retained.is_empty() {
        value["owner_decisions"] = json!(retained);
    }
    let retained_count = value["owner_decisions"].as_array().map_or(0, Vec::len);
    if total > retained_count {
        value["owner_decisions_omitted"] = json!(total - retained_count);
    }
    if !earlier.is_empty() {
        value["earlier_owner_messages"] = json!(earlier);
        value["earlier_owner_messages_read_with"] =
            json!("read_source steering:<event_id>:constraint (full text, size_chars and sha256)");
    }
    if more {
        value["older_owner_messages"] = json!("older still: list_sources, then read_source with steering:<id>:constraint; the capsule lists their ids");
    }
    Ok(value)
}

/// Typical size of an execution brief, in characters of its JSON. A brief above it
/// sheds the reference material below, in order. The assignment itself
/// (objective or its source, scope, required reading, delivered digests and
/// pages) remains available in full.
pub const BRIEF_CHARS: usize = 12_000;

const INLINE_CONTEXT_BYTES: usize = 6_000;
pub const PAGED_OBJECTIVE_NOTE: &str =
    "Read objective_source in full before acting on the assignment objective.";

fn worker_source(kind: &str, body: &[u8]) -> (String, String) {
    let digest = crate::digest(body);
    (format!("{kind}:{}", &digest[..48]), digest)
}

/// The content-addressed source reference and full SHA-256 for a serialized
/// plan context. The reference fits the existing read_source schema.
pub fn coordinator_context_source(body: &[u8]) -> (String, String) {
    worker_source("plan-context", body)
}

pub fn execution_objective_source(objective: &str) -> (String, String) {
    worker_source("plan-objective", objective.as_bytes())
}

pub fn competency_reason_source(reason: &str) -> (String, String) {
    worker_source("plan-competency", reason.as_bytes())
}

pub fn paged_execution_objective(objective: &str) -> Option<Value> {
    paged_worker_text(objective, execution_objective_source)
}

fn paged_worker_text(text: &str, source: fn(&str) -> (String, String)) -> Option<Value> {
    const INLINE_TEXT_BYTES: usize = 4_000;
    if text.len() <= INLINE_TEXT_BYTES && json!(text).to_string().len() <= INLINE_TEXT_BYTES {
        return None;
    }
    let (source_ref, sha256) = source(text);
    Some(json!({
        "source_ref":source_ref,
        "sha256":sha256,
        "size_bytes":text.len(),
        "guidance":"Read the exact text with read_source. Start at offset 0, follow next_offset until null, and decode each chunk according to its encoding.",
    }))
}

fn coordinator_context(plan_node: &Value) -> Option<Value> {
    let context = plan_node.get("context").filter(|c| c.is_object())?;
    let body = context.to_string();
    if body.len() <= INLINE_CONTEXT_BYTES {
        return crate::plan_context::brief(plan_node);
    }
    let (source_ref, sha256) = coordinator_context_source(body.as_bytes());
    Some(json!({
        "from":"coordinator",
        "source_ref":source_ref,
        "sha256":sha256,
        "size_bytes":body.len(),
        "guidance":"Before working from this context, read its full JSON with read_source. Start at offset 0, follow next_offset until null, and decode each chunk according to its encoding. The node scope still decides what you may change.",
    }))
}

/// Hold an execution brief to [`BRIEF_CHARS`] where the reference material allows.
/// Reduced parts become ids and counts, and `brief_budget` records
/// `truncated: true`, the original size and what was reduced.
pub fn bound(brief: &mut Value) {
    if let Some(note) = brief["objective"]
        .as_str()
        .and_then(crate::lifecycle::worker_checks::command_citation_guidance)
    {
        brief["command_citations"] = json!(note);
    }
    let size = |v: &Value| v.to_string().chars().count();
    let original = size(brief);
    if original <= BRIEF_CHARS {
        return;
    }
    let mut reduced: Vec<&str> = Vec::new();
    // Owner answers and write denials are never reduced here.
    let steps: [(&str, fn(&mut Value)); 3] = [
        ("predecessor_digest summaries", |b| {
            for entry in b["predecessor_digest"].as_array_mut().into_iter().flatten() {
                if let Some(text) = entry["summary"].as_str() {
                    entry["summary"] = json!(text.chars().take(300).collect::<String>());
                }
                entry["changed_files"]["paths"] = json!([]);
            }
        }),
        ("earlier_owner_messages", |b| {
            if let Some(list) = b["constraints"]["earlier_owner_messages"].as_array() {
                let ids: Vec<Value> = list.iter().map(|m| m["event_id"].clone()).collect();
                b["constraints"]["earlier_owner_messages"] = json!({"ids":ids,
                    "read_with":"read_source steering:<id>:constraint"});
            }
        }),
        ("predecessor_reports", |b| {
            if let Some(list) = b["predecessor_reports"].as_array().cloned() {
                if list.len() > 6 {
                    let rest = list.len() - 6;
                    let mut kept: Vec<Value> = list.into_iter().take(6).collect();
                    kept.push(json!({"more_reports":rest,"read_with":"list_reports"}));
                    b["predecessor_reports"] = json!(kept);
                }
            }
        }),
    ];
    for (name, step) in steps {
        if size(brief) <= BRIEF_CHARS {
            break;
        }
        let before = size(brief);
        step(brief);
        if size(brief) < before {
            reduced.push(name);
        }
    }
    brief["brief_budget"] = json!({"truncated":!reduced.is_empty(),"original_characters":original,
        "characters":size(brief),"limit":BRIEF_CHARS,"reduced":reduced,
        "source":"read_capsule, read_report, list_sources and read_source"});
}

/// What the plan requires for acceptance: the runtime's own verification commands.
fn acceptance(db: &Connection, task: &str) -> CoreResult<Value> {
    let plan: Option<String> = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let plan: Value = plan
        .map(|p| serde_json::from_str(&p))
        .transpose()?
        .unwrap_or(Value::Null);
    let commands: Vec<Value> = plan["verification"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            if c.to_string().chars().count() <= 600 {
                c.clone()
            } else {
                bounded(&c.to_string(), 600)
            }
        })
        .collect();
    Ok(json!({"deliver":"the objective, within the scope",
        "verification_commands":commands,
        "accepted_when":"these commands pass when the runtime runs them after the independent review approves"}))
}

/// Resolve the task's owner language (`domain::task_language_tx`) and keep the
/// `task_language` row in step with it, for every reader of that table.
pub fn record_language_tx(db: &rusqlite::Transaction<'_>, task: &str) -> CoreResult<&'static str> {
    let language = crate::lifecycle::domain::task_language_tx(db, task)?;
    db.execute(
        "INSERT INTO task_language(task_id,language) SELECT ?1,?2 WHERE EXISTS(SELECT 1 FROM tasks WHERE id=?1)
         ON CONFLICT(task_id) DO UPDATE SET language=excluded.language WHERE language IS NOT excluded.language",
        (task, language),
    )?;
    Ok(language)
}

/// The brief fields the runtime adds to an assignment: acceptance, constraints,
/// predecessor reports, the report skeleton and worker question language.
/// The runtime-provided baseline assertion helper, relative to the runtime root.
pub const BASELINE_HELPER: &str = "scripts/expect-failure.sh";

static RUNTIME_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// The service records the directory its runtime payload (including the baseline
/// helper) lives in, so a baseline node's brief names an absolute, runnable path even
/// when the project being worked on has no `scripts/` of its own. Set once at start.
pub fn set_runtime_root(root: std::path::PathBuf) {
    let _ = RUNTIME_ROOT.set(root);
}

fn baseline_helper_path() -> String {
    RUNTIME_ROOT
        .get()
        .map(|root| root.join(BASELINE_HELPER))
        .filter(|path| path.is_file())
        .map_or_else(
            || BASELINE_HELPER.to_owned(),
            |path| path.to_string_lossy().into_owned(),
        )
}

/// What a test-first baseline node's worker is told: the helper that turns the expected
/// failure into a passing check, and what stays with the dependent nodes.
pub fn baseline_guidance() -> Value {
    let helper = baseline_helper_path();
    json!({
        "helper": helper,
        "usage": format!("{helper} [--exit STATUS] --match TEXT [--match TEXT]... -- COMMAND [ARGS...]"),
        "guidance": "This node is a test-first baseline: show the new regression failing before the source fix. Do not edit production code. Run the regression through the helper, naming the expected failing test and failure text with --match (and the exact exit status with --exit when known). The helper keeps the full output and exits 0 only when the run failed as named; it exits nonzero when the regression passes or fails differently. Cite that helper run, with its own receipt, as this node's passed check; a raw nonzero test run is not a passed check. Report the failing output in your report. The source fix and the later passing regression belong to the dependent nodes."
    })
}

pub fn extras(
    db: &Connection,
    task: &str,
    node: &str,
    role: &str,
    stage: &str,
) -> CoreResult<Value> {
    let mut v = json!({"acceptance":acceptance(db, task)?,"constraints":constraints(db, task)?,
        "report":skeleton(role, stage),"user_question_language":"en"});
    if stage != "review" {
        if let Some(plan) = crate::lifecycle::plan::plan_in_force(db, task)? {
            if let Some(mut choice) = crate::lifecycle::plan::competency_decision(
                &crate::lifecycle::plan::node_routing(&plan, node),
            ) {
                if let Some(source) = choice["base_sufficiency_reason"]
                    .as_str()
                    .and_then(|reason| paged_worker_text(reason, competency_reason_source))
                {
                    choice["base_sufficiency_reason"] = source;
                }
                v["competency_decision"] = choice;
            }
            if plan["tasks"].as_array().is_some_and(|tasks| {
                tasks
                    .iter()
                    .any(|n| n["id"] == node && n["test_first_baseline"] == true)
            }) {
                v["test_first_baseline"] = baseline_guidance();
            }
        }
        if let Some(plan) = crate::lifecycle::plan::plan_in_force(db, task)? {
            if let Some(tools) = plan["tasks"]
                .as_array()
                .and_then(|tasks| tasks.iter().find(|n| n["id"] == node))
                .and_then(|n| n.get("required_tools"))
            {
                v["required_tools"] = tools.clone();
            }
            if let Some(context) = plan["tasks"]
                .as_array()
                .and_then(|tasks| tasks.iter().find(|n| n["id"] == node))
                .and_then(coordinator_context)
            {
                v["coordinator_context"] = context;
            }
        }
        if let Some(steps) = crate::lifecycle::plan_merge::fused_from(db, task, node)? {
            v["fused_from"] = json!({"plan_nodes":steps,
                "guidance":"The runtime fused these consecutive plan steps into this one assignment. Do the steps in order, run each step's own check, and report each step's result and checks under its plan node id."});
        }
        let digest = predecessor_digest(db, task, node)?;
        if !digest.is_empty() {
            v["predecessor_digest"] = json!(digest);
        }
        let reports = predecessor_reports(db, task, node)?;
        if !reports.is_empty() {
            v["predecessor_reports"] = json!(reports);
        }
        let required = crate::required_reports::selected(db, task, node)?;
        if !required.is_empty() {
            v["required_reports"] = json!(required);
            v["required_reports_guidance"] = json!("The runtime delivers a digest of each required report; it counts as reading that report, together with the essential-section pages delivered with it. Read further with read_report only for a detail the work needs that the digest does not cover, and finish any delivered page that still has next_cursor before submitting. Other predecessor reports are available when needed.");
        }
        if node != "_consultation" {
            let revision: Option<i64> = db
                .query_row(
                    "SELECT revision FROM runtime_tasks WHERE task_id=?",
                    [task],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(revision) = revision {
                if let Some(advice) =
                    crate::lifecycle::plan::previous_consultation(db, task, revision)?
                {
                    v["previous_consultation"] = advice;
                }
            }
        }
    }
    if node == "_consultation" {
        let plan: Option<String> = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |row| row.get(0),
        )?;
        if let Some(plan) = plan {
            let plan: Value = serde_json::from_str(&plan)?;
            let proposed = plan["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["id"] != "_consultation");
            let total = proposed.clone().count();
            let nodes = proposed.take(12).map(|item| json!({
                "node":item["id"],"role":item["role"],"dependencies":item["dependencies"],
                "objective":item["objective"].as_str().map(|s| s.chars().take(500).collect::<String>()),
                "scope":item["scope"].as_array().into_iter().flatten().take(8).collect::<Vec<_>>(),
            })).collect::<Vec<_>>();
            v["consultation_plan"] = json!({"nodes":nodes,"nodes_total":total,
                "verification":plan["verification"],
                "competency_decisions":crate::lifecycle::plan::plan_competency_decisions(&plan)});
        }
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_coordinator_context_has_one_source_in_a_bounded_brief() {
        let node = json!({"context":{
            "files":[{"path":"src/lib.rs","why":"W".repeat(12_000)}],
            "facts":vec!["small fact"; 2000],
            "decisions":["🧪".repeat(20_000)],
            "avoid":["ignored/"],
        }});
        let context = coordinator_context(&node).unwrap();
        let body = node["context"].to_string();
        let (reference, digest) = coordinator_context_source(body.as_bytes());
        assert_eq!(context["source_ref"], reference);
        assert!(reference.len() <= 64);
        assert_eq!(context["sha256"], digest);
        assert_eq!(context["size_bytes"], body.len());
        assert!(context["guidance"]
            .as_str()
            .unwrap()
            .contains("next_offset"));
        assert!(context.to_string().len() < BRIEF_CHARS);

        let node = json!({"context":{"facts":["still inline"]}});
        let context = coordinator_context(&node).unwrap();
        assert_eq!(context["facts"][0], "still inline");
        assert!(context.get("source_ref").is_none());
    }

    #[test]
    fn long_execution_objective_is_paged() {
        let objective = "objective 🧪".repeat(4_000);
        let source = paged_execution_objective(&objective).unwrap();
        let (reference, digest) = execution_objective_source(&objective);
        assert_eq!(source["source_ref"], reference);
        assert_eq!(source["sha256"], digest);
        assert_eq!(source["size_bytes"], objective.len());
        assert!(source.to_string().len() < BRIEF_CHARS);
        assert!(paged_execution_objective("Short objective.").is_none());
    }

    #[test]
    fn objective_citations_keep_owner_text_and_explain_channel_scope() {
        for objective in [
            "Inspect lo_123456abcdef and lo_abcdef123456",
            "Check native-command:0123456789ab-0123456789ab",
        ] {
            let mut brief = json!({"objective":objective});
            bound(&mut brief);
            assert_eq!(brief["objective"], objective);
            let guidance = brief["command_citations"].as_str().unwrap();
            for phrase in [
                "read_report",
                "command_status",
                "explicitly authorized",
                "Do not probe",
            ] {
                assert!(guidance.contains(phrase));
            }
        }
    }
    fn file_headings(template: &str) -> Vec<String> {
        let text = std::fs::read_to_string(format!(
            "{}/../../report-templates/{template}.md",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        text.lines()
            .filter_map(|l| l.strip_prefix("## "))
            .map(str::to_owned)
            .collect()
    }
    #[test]
    fn every_structure_follows_its_template_file_in_order() {
        for template in [
            "general",
            "implementation",
            "investigation",
            "verification",
            "planning",
            "documentation",
            "synthesis",
        ] {
            let table: Vec<String> = sections(template, "execution")
                .iter()
                .map(|s| s.heading.to_owned())
                .collect();
            assert_eq!(table, file_headings(template), "{template}");
            assert!(sections(template, "execution").iter().any(|s| s.required));
        }
        let review: Vec<_> = sections("general", "review")
            .iter()
            .filter(|s| s.required)
            .map(|s| s.heading)
            .collect();
        assert_eq!(review, ["Verdict", "Findings", "Coverage"]);
    }
    #[test]
    fn the_runtime_chooses_the_template_from_profile_and_stage() {
        assert_eq!(
            template_for("worker-backend-dev", "execution"),
            "implementation"
        );
        assert_eq!(
            template_for("worker-explorer", "execution"),
            "investigation"
        );
        assert_eq!(
            template_for("worker-technical-writer", "execution"),
            "documentation"
        );
        assert_eq!(template_for("worker-architect", "execution"), "planning");
        assert_eq!(
            template_for("worker-qa-engineer", "execution"),
            "verification"
        );
        assert_eq!(
            template_for("worker-senior-consultant", "execution"),
            "general"
        );
        assert_eq!(template_for("worker-code-reviewer", "review"), "general");
        assert_eq!(template_for("worker-backend-dev", "review"), "general");
        assert_eq!(template_for("unknown", "execution"), "general");
    }
    #[test]
    fn heading_presence_is_case_and_space_tolerant_and_ignores_code() {
        let report = "# T\n\n##   changes \n\nx\n\n## VERIFICATION ##\n\n```\n## Risks and remaining work\n```\n";
        assert_eq!(
            missing_sections(report, "worker-backend-dev", "execution"),
            ["## Risks and remaining work"]
        );
        let fixed = format!("{report}\n## Risks  and Remaining work\n");
        assert!(missing_sections(&fixed, "worker-backend-dev", "execution").is_empty());
        // Level three or a different wording is not the section.
        assert_eq!(
            missing_sections(
                "### Verdict\n## Findings\n## Scope\n",
                "worker-code-reviewer",
                "review"
            ),
            ["## Verdict", "## Coverage"]
        );
    }
    #[test]
    fn only_template_guidance_comments_count_as_left_over_guidance() {
        assert!(!guidance_remaining(
            "# Report\n\nThe page uses <!-- a comment --> in its HTML.\n"
        ));
        let line = include_str!("../../../report-templates/implementation.md")
            .lines()
            .find(|l| l.starts_with("<!--"))
            .unwrap();
        assert!(guidance_remaining(&format!("# Report\n\n{line}\n")));
    }
    /// Three replans (revisions 1 to 4) and six fix rounds (2, 2, 0 and 2), each work
    /// and fix node writing, each with a published report. Returns the report id of
    /// every node by `(revision, node)`; the last review of revision 4 is pending.
    fn long_history(
        db: &rusqlite::Transaction<'_>,
    ) -> crate::CoreResult<BTreeMap<(i64, String), String>> {
        let mut reports = BTreeMap::new();
        let mut counter = 0u32;
        for (revision, rounds) in [(1i64, 2), (2, 2), (3, 0), (4, 2)] {
            let mut ids: Vec<String> = Vec::new();
            let mut add = |id: &str,
                           role: &str,
                           stage: &str,
                           deps: &[String],
                           wrote: bool,
                           done: bool|
             -> crate::CoreResult<()> {
                counter += 1;
                let assignment = format!("a{counter}");
                let report = format!("r_{counter:012x}");
                let result = done.then(|| json!({"report_ref":report}).to_string());
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('t',?,?,?,'o',?,'[\"src\"]',?,?,?,?)",
                    (
                        revision,
                        id,
                        role,
                        json!(deps).to_string(),
                        stage,
                        if done { "completed" } else { "pending" },
                        &assignment,
                        result,
                    ),
                )?;
                if done {
                    db.execute("INSERT INTO reports(id,task_id,kind,filename,created_at) VALUES (?,'t','report',?,'0')", (&report, format!("{report}.md")))?;
                    db.execute("INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes) VALUES (?,'T','S','x','0','d',12100)", [&report])?;
                    reports.insert((revision, id.to_owned()), report);
                }
                if wrote {
                    let channel = format!("ch{counter}");
                    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
                        VALUES (?,'x','t','p','worker',?,'x',1,'0')", (&channel, &assignment))?;
                    crate::lifecycle::event_tx(
                        db,
                        "t",
                        "NATIVE_PROJECT_WRITTEN",
                        json!({"channel_id":channel,"path":"src/a.rs"}),
                    )?;
                }
                Ok(())
            };
            add("work", "worker-backend-dev", "execution", &[], true, true)?;
            ids.push("work".into());
            add("scan", "worker-explorer", "execution", &[], false, true)?;
            ids.push("scan".into());
            add(
                "docs",
                "worker-technical-writer",
                "execution",
                &[],
                false,
                true,
            )?;
            ids.push("docs".into());
            if revision > 1 {
                add(
                    "_consultation",
                    "worker-senior-consultant",
                    "execution",
                    &[],
                    false,
                    true,
                )?;
                ids.push("_consultation".into());
            }
            for k in 1..=rounds {
                let review = format!("_review_{k}");
                add(
                    &review,
                    "worker-code-reviewer",
                    "review",
                    &ids.clone(),
                    false,
                    true,
                )?;
                ids.push(review.clone());
                let fix = format!("_fix_{k}_work");
                add(
                    &fix,
                    "worker-backend-dev",
                    "execution",
                    &[review],
                    true,
                    true,
                )?;
                ids.push(fix);
            }
            let last = format!("_review_{}", rounds + 1);
            add(
                &last,
                "worker-code-reviewer",
                "review",
                &ids.clone(),
                false,
                revision < 4,
            )?;
        }
        db.execute("UPDATE runtime_tasks SET revision=4 WHERE task_id='t'", [])?;
        Ok(reports)
    }
    fn ids(list: &Value) -> Vec<String> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|e| e["report_id"].as_str().unwrap().to_owned())
            .collect()
    }
    /// After three replans and six fix rounds the current review requires only its
    /// round: the last fix and the review that asked for it. Everything older,
    /// across revisions, is optional and bounded; the first review of a revision
    /// requires the writing work only.
    #[test]
    fn review_reading_is_bounded_to_the_current_round() {
        use crate::{lifecycle::TaskMachine, OpenMode, ProjectKey, StoreChannel};
        let root = std::env::temp_dir().join(format!("review-reading-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = crate::Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        TaskMachine::new(&store)
            .create("t", "Goal", "owner")
            .unwrap();
        let reports = store.write(|db| long_history(db)).unwrap();
        let r = |rev: i64, id: &str| reports[&(rev, id.to_owned())].clone();
        let split = store
            .read(|db| review_reports(db, "t", "_review_3"))
            .unwrap();
        let repaired = store
            .read(|db| {
                review_reports_for_inputs(db, "t", "_review_3", &json!({"scan":["src/work.rs"]}))
            })
            .unwrap();
        assert_eq!(
            ids(&repaired["required"]),
            [r(4, "scan"), r(4, "_review_2"), r(4, "_fix_2_work")]
        );
        assert!(!ids(&repaired["optional"]).contains(&r(4, "scan")));
        assert_eq!(
            ids(&split["required"]),
            [r(4, "_review_2"), r(4, "_fix_2_work")]
        );
        let required = &split["required"][0];
        assert_eq!(required["node"], "_review_2");
        assert_eq!(required["pages_at_most"], 2);
        assert_eq!(required["page_characters"], PAGE_CHARACTERS);
        let optional = split["optional"].as_array().unwrap();
        assert_eq!(optional.len(), OPTIONAL_REVIEW_REPORTS);
        // 6 other reports of revision 4 plus 8, 9 and 5 of revisions 1 to 3.
        assert_eq!(
            split["optional_more"],
            6 + 8 + 9 + 5 - OPTIONAL_REVIEW_REPORTS
        );
        assert_eq!(optional[0]["report_id"], r(4, "_fix_1_work"));
        assert_eq!(optional[0]["why_optional"], "earlier_round");
        assert!(optional
            .iter()
            .any(|e| e["why_optional"] == "earlier_plan" && e["revision"] == 3));
        assert!(split["unavailable"].as_array().unwrap().is_empty());
        // The first review of a revision requires the work that wrote, not the
        // explorer or the consultation (both optional).
        let first = store
            .read(|db| review_reports(db, "t", "_review_1"))
            .unwrap();
        assert_eq!(ids(&first["required"]), [r(4, "work")]);
        let optional = ids(&first["optional"]);
        assert!(optional.contains(&r(4, "scan")) && optional.contains(&r(4, "_consultation")));
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_nodes SET result_json=json_set(result_json,'$.checks',json(?))
                WHERE task_id='t' AND revision=4 AND node_id='scan'",
                    [
                        json!([{"replacement_review":{"status":"pending","criterion":"scan"}}])
                            .to_string(),
                    ],
                )?;
                Ok(())
            })
            .unwrap();
        let current = store
            .read(|db| review_reports(db, "t", "_review_1"))
            .unwrap();
        assert!(ids(&current["required"]).contains(&r(4, "scan")));
        let later = store
            .read(|db| review_reports(db, "t", "_review_3"))
            .unwrap();
        assert!(!ids(&later["required"]).contains(&r(4, "scan")));
        // A required report without a published edition is unavailable, not required.
        store
            .write(|db| {
                db.execute("UPDATE runtime_nodes SET result_json=? WHERE task_id='t' AND revision=4 AND node_id='_fix_2_work'",
                    [json!({"report_ref":"r_ffffffffffff"}).to_string()])?;
                Ok(())
            })
            .unwrap();
        let split = store
            .read(|db| review_reports(db, "t", "_review_3"))
            .unwrap();
        assert_eq!(ids(&split["required"]), [r(4, "_review_2")]);
        assert_eq!(ids(&split["unavailable"]), ["r_ffffffffffff"]);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
