//! Canonical portable instructions embedded at build time; no Python at session time.
//! Regenerate/check with `scripts/cortex-xtask.sh check-generated` (crates/cortex-xtask).
use cortex_core::{CoreError, CoreResult};
use cortex_engine::{environment::EngineKind, schema};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, sync::OnceLock};

pub(crate) const WORKER_LANGUAGE_DIRECTIVE: &str =
    "Worker communication language: English. Write all worker-authored text in English, including visible analysis, \
progress, reports, review findings, questions and options, summaries and final responses. This applies after every \
continuation. Preserve exact source quotations and data, and follow the required language for project artifacts.";

/// A fresh runtime directive included in every coordinator prompt.
pub(crate) fn coordinator_language_directive(language: &str) -> String {
    let selected = if language == "ru" {
        "Russian"
    } else {
        "English"
    };
    format!("Owner-selected response language: {language}. Use {selected} only for your prose in the owner’s coordinator chat feed: \
messages and progress, result clarifications, questions and their topics and choices, and final answers and any unresolved verification descriptions. \
Write that prose directly in {selected} on every turn, even after reading material in another language. Summarize evidence in {selected} \
and mark exact quotations as quotations. Write everything outside the feed in English, including plans, worker briefs, consultant requests, \
and all report titles, summaries, bodies and sprint deliverables. English publication is mandatory: do not ask the owner to approve it. \
If a publication is refused for its language, correct the named prose and resubmit. Preserve exact commands and arguments, paths, identifiers, \
source quotations, and the requested language of project artifacts. \
{TOOL_ERROR_SILENCE}")
}

/// Part of every coordinator prompt: a refused tool call is corrected and repeated
/// without chat prose. The runtime also holds such prose back from the owner's feed
/// when the next tool call follows it.
pub(crate) const TOOL_ERROR_SILENCE: &str = "When a tool reply is an error, write no chat text about it: correct the call from the reply's field, hint and next, and call the tool again at once. Never announce a fix or retry (for example 'Removing work_kind and retrying' or 'Need to add delivers').";

/// The first line of the runtime's one chat-language correction prompt.
pub(crate) const CHAT_LANGUAGE_CORRECTION: &str = "Cortex chat-language correction.";

/// The runtime's single follow-up prompt, in the same coordinator session, for chat
/// prose that was withheld from the owner's feed because it was not written in the
/// selected language. It is never shown to the owner.
pub(crate) fn chat_language_correction(language: &str, withheld: &str) -> String {
    let selected = if language == "ru" {
        "Russian"
    } else {
        "English"
    };
    format!("{CHAT_LANGUAGE_CORRECTION} Owner-selected response language: {language}. Part of your last chat message was not shown \
to the owner because it was not written in {selected}. Restate that content now for the owner as one chat message written entirely \
in {selected}. Keep exact quotations, commands, paths and identifiers verbatim and mark quotations as quotations. Do not call tools, \
do not repeat other work and do not mention this correction.\n\nWithheld text:\n{withheld}")
}

#[derive(Deserialize)]
struct Profile {
    kind: String,
    body: String,
    skills: Vec<String>,
}
#[derive(Deserialize)]
struct Bundle {
    version: u32,
    profiles: BTreeMap<String, Profile>,
    #[serde(rename = "legacySkills", default)]
    legacy_skills: BTreeMap<String, Vec<String>>,
    skills: BTreeMap<String, String>,
    competencies: BTreeMap<String, String>,
}
fn bundle() -> &'static Bundle {
    static DATA: OnceLock<Bundle> = OnceLock::new();
    DATA.get_or_init(|| {
        let data: Bundle = serde_json::from_str(include_str!("../schema/instructions.json"))
            .expect("generated native instruction data");
        assert_eq!(data.version, 1);
        data
    })
}
fn profile(name: &str) -> CoreResult<&'static Profile> {
    let canonical =
        cortex_core::lifecycle::plan::legacy_profile(name).map_or(name, |(profile, _)| profile);
    bundle()
        .profiles
        .get(canonical)
        .ok_or(CoreError::Refused("native_profile_unavailable"))
}
fn profile_skills(name: &str) -> CoreResult<&'static [String]> {
    if let Some(skills) = bundle().legacy_skills.get(name) {
        return Ok(skills);
    }
    Ok(&profile(name)?.skills)
}

pub(crate) fn is_profile(name: &str) -> bool {
    profile(name).is_ok()
}
/// One capability filter shared by the gateway and instruction renderer.
pub(crate) fn supports(stage: Option<&str>, name: &str) -> bool {
    use cortex_core::lifecycle::shared_conflict as conflict;
    if stage == Some(conflict::STAGE) {
        return name == conflict::ASSIGN || schema::active_steering_read(name);
    }
    if matches!(name, conflict::READ | conflict::SUBMIT) {
        return stage == Some("execution");
    }
    if stage == Some("peer_coordination") {
        return matches!(name, "peer_coordination" | "tools_discover");
    }
    if stage == Some(cortex_core::lifecycle::steering::ACTIVE_STAGE) {
        return matches!(
            name,
            "steer_plan" | "steer_worker" | "steer_worker_stop" | "peer_coordination"
        ) || schema::active_steering_read(name);
    }
    if stage == Some(cortex_core::lifecycle::obstacles::DECISION_STAGE) {
        return matches!(
            name,
            "owner_decision_retry" | "user_question_request" | "worker_question_resolve"
        ) || schema::active_steering_read(name);
    }
    if stage == Some("technical_recovery") {
        return name == cortex_core::channels::TECHNICAL_RECOVERY_TOOL
            || schema::active_steering_read(name);
    }
    use cortex_core::lifecycle::waits::dependency;
    if stage == Some(dependency::STAGE) {
        return name == dependency::RESOLVE || schema::active_steering_read(name);
    }
    if stage == Some("handoff") {
        return name == "handoff_retry" || schema::active_steering_read(name);
    }
    match name {
        "read_skill"
        | "list_project_skills"
        | "read_batch"
        | "ask_question"
        | "user_question_request"
        | "answer_submit"
        | "plan_submit"
        | "start_review"
        | "start_verification"
        | "handoff_retry"
        | "list_route_options"
        | "synthesis_submit"
        | "peer_coordination"
        | "verification_submit"
        | "audit_predecessor_check"
        | "replan_request"
        | "scope_request"
        | "escalation_request"
        | "sprint_plan_submit"
        | "sprint_revision_submit"
        | crate::native_release_verification::TOOL
        | crate::native_route_request::TOOL
        | crate::native_related::TOOL
        | crate::native_task_proposals::CREATE
        | crate::native_task_proposals::EDIT => true,
        dependency::REQUEST
        | dependency::CHECKPOINT
        | cortex_core::workspace::worktrees::assignments::READ_DEPENDENCY_FILE => {
            stage == Some("execution")
        }
        "result_submit" | "command_wait" | "external_job_wait" => {
            matches!(stage, Some("execution" | "review"))
        }
        cortex_core::scheduler::policy::SHARED_FILE_COORDINATION => {
            stage.is_none() || stage == Some("execution")
        }
        _ => {
            crate::native_documents::supports(name)
                || crate::native_access::supports(name)
                || crate::native_sources::supports(name)
                || crate::native_project::supports(name)
                || crate::native_project_ops::supports(name)
                || crate::native_context_tools::supports(name)
                || crate::native_commands::supports(name)
        }
    }
}
/// Discovery and the mechanically rendered cheat sheet use the final native
/// capability set, including batch member schemas and paging guidance.
pub(crate) fn catalogue(
    role: &str,
    profile: Option<&str>,
    stage: Option<&str>,
) -> Result<Vec<Value>, cortex_engine::Error> {
    let mut tools = schema::catalogue(role, profile, stage)?;
    tools.retain(|tool| supports(stage, tool["name"].as_str().unwrap_or("")));
    schema::describe_batch_members(&mut tools);
    Ok(tools)
}

pub(crate) fn read_skill(name: &str, skill: &str) -> CoreResult<&'static str> {
    let p = profile(name)?;
    // The role's own id is advertised in its read_skill enum: serve its own body.
    if skill == name {
        return Some(p.body.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or(CoreError::Refused("native_skill_unavailable"));
    }
    if !profile_skills(name)?.iter().any(|id| id == skill) {
        return Err(CoreError::Refused("native_skill_unavailable"));
    }
    bundle()
        .skills
        .get(skill)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or(CoreError::Refused("native_skill_unavailable"))
}
/// Whether `skill` is a Cortex shared/reference id or a profile id of any role.
pub(crate) fn is_bundled(skill: &str) -> bool {
    bundle().skills.contains_key(skill)
        || bundle().profiles.contains_key(skill)
        || cortex_core::lifecycle::plan::legacy_profile(skill).is_some()
}
/// Cortex skill ids readable by this profile, for precise refusals.
pub(crate) fn skill_ids(name: &str) -> Vec<&'static str> {
    profile_skills(name)
        .map(|skills| skills.iter().map(String::as_str).collect())
        .unwrap_or_default()
}
/// Opening rule of a Claude execution or review worker prompt. Instruction only:
/// the installed engine offers no switch that stops assistant text, and the
/// runtime records whatever text is generated.
pub(crate) const TOOL_CALLS_ONLY: &str = "# Output rule: tool calls only\n\n\
This session is a delegated Cortex worker. While work remains, respond only with tool calls: no plan, announcement, \
progress note, finding or summary as assistant text. Nobody reads that text; the runtime only records it. \
Findings, decisions, risks and the report go into tool arguments (`result_submit` or an owned report draft), \
and a genuine owner question goes through `ask_question`. \
Wherever the instructions below say to explain, state or report something, they mean those tool arguments. \
After the final tool call, end the turn without text, or with at most one short sentence.\n\n";
/// Closing restatement of [`TOOL_CALLS_ONLY`], the last text of the prompt.
pub(crate) const TOOL_CALLS_ONLY_AGAIN: &str = "\n# Output rule: tool calls only (repeated)\n\n\
While work remains, respond only with tool calls: no plan, announcement, progress update, finding or summary as assistant text before, between or after tool calls. \
Everything goes into tool arguments. \
After the final tool call, end without text, or with one short sentence at most.\n";
/// Adds a later prompt part before a closing [`TOOL_CALLS_ONLY_AGAIN`], which
/// stays the last text; without one, `part` is appended.
pub(crate) fn append(text: &mut String, part: &str) {
    let end = text
        .strip_suffix(TOOL_CALLS_ONLY_AGAIN)
        .map_or(text.len(), str::len);
    text.insert_str(end, part);
}

fn competency_section(id: &str, body: &str) -> String {
    format!("\n\n## Competency: {id}\n\n{body}\n")
}

/// The competency sections `modules` (as [`append_competencies`] reports them) added
/// to an instruction text, in order.
pub(crate) fn competency_sections(modules: &[Value]) -> Vec<String> {
    modules
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            Some(competency_section(id, bundle().competencies.get(id)?))
        })
        .collect()
}

/// The instruction text without the node's competency sections: the part that stays the
/// same for every node of a role on one route, so a session may continue on a node whose
/// plan selected other competency modules (the new modules then travel in the brief).
pub(crate) fn without_competencies(text: &str, modules: &[Value]) -> String {
    let mut out = text.to_owned();
    for section in competency_sections(modules) {
        if let Some(at) = out.find(&section) {
            out.replace_range(at..at + section.len(), "");
        }
    }
    out
}

pub(crate) fn append_competencies(text: &mut String, ids: &[String]) -> CoreResult<Vec<Value>> {
    let mut assembled = Vec::with_capacity(ids.len());
    for id in ids {
        let body = bundle()
            .competencies
            .get(id)
            .ok_or(CoreError::Refused("native_competency_unavailable"))?;
        let section = competency_section(id, body);
        let source = crate::native_project::digest(body.as_bytes());
        assembled.push(serde_json::json!({"id":id,"version":format!("sha256:{source}"),
            "source_sha256":source,"source_bytes":body.len(),
            "section_sha256":crate::native_project::digest(section.as_bytes()),"section_bytes":section.len()}));
        append(text, &section);
    }
    Ok(assembled)
}
const CODE_MODE_SHEET_BUDGET: usize = 6_000;

/// The names Claude can call. A bare Cortex name (`project_edit`) is reported as an
/// unavailable tool by this engine and cost workers extra calls.
const CLAUDE_TOOL_NAMES: &str = "\nCall every Cortex tool by its full engine name `mcp__cortex__<name>`, for example `mcp__cortex__project_edit`. The bare name is not callable on this engine.\n";

/// The role/stage comes from Core's authenticated channel, not an engine request.
/// Only the tools actually served on that channel appear in the Codex supplement.
pub(crate) fn compose(name: &str, stage: Option<&str>, engine: EngineKind) -> CoreResult<String> {
    let p = profile(name)?;
    if p.body.trim().is_empty() {
        return Err(CoreError::Refused("native_instructions_unavailable"));
    }
    let role = if p.kind == "coordinator" {
        "coordinator"
    } else {
        "worker"
    };
    let tools = catalogue(role, (role == "worker").then_some(name), stage)
        .map_err(|_| CoreError::Refused("native_profile_unavailable"))?;
    // Claude execution workers and reviewers get the no-text rule first and last.
    let silent = engine == EngineKind::Claude
        && role == "worker"
        && name != "worker-senior-consultant"
        && matches!(stage, Some("execution" | "review"));
    let mut text = String::new();
    if silent {
        text.push_str(TOOL_CALLS_ONLY);
    }
    text.push_str(&p.body);
    if tools.iter().any(|tool| tool["name"] == "plan_submit") {
        text.push_str("\n## Native capability boundary\n\nCall only tools advertised on this channel. Never substitute native engine mutations or invented receipts.\n\nYour tools_discover lists only your channel. For even a single file or directory change, use plan_submit to assign a general worker the authorized paths and a check. Carry any owner requirement to use project tools into the assignment. The worker can use project_write, project_edit or project_mkdir within its permissions. Their absence here is expected and does not block planning. When plan_submit returns PLAN_READY, end this turn immediately so Cortex can start the assignments.\n");
    } else {
        text.push_str("\n## Native capability boundary\n\nOnly the tools advertised on this channel are available. Report a missing capability; never replace it with native engine mutations or invented receipts.\n");
    }
    if tools.iter().any(|tool| tool["name"] == "start_review") {
        text.push_str("\nUse start_review or start_verification for a ready phase. End the turn on acceptance.\n");
    }
    if tools.iter().any(|tool| tool["name"] == "outside_command") {
        text.push_str("\nFor an in-scope host operation that needs outside_command, call it directly; in Workspace Auto that includes probes and dependency installs in a linked checkout. The runtime evaluates each request under the current access mode: report a refusal as returned and respect a denial.\n");
        text.push_str("\nA sudo preflight result of password_needed only records that sudo -n true failed. When the task permits the privileged operation and allows password prompts, submit the exact operation through outside_command with plain sudo so Workspace can show the owner its private Password for sudo prompt. Keep passwords out of chat, questions and command arguments.\n");
        text.push_str("\nBefore a Docker test on a shared daemon, read the launcher and Compose files from the actual execution checkout and check project and resource names, ports, paths, external volumes and networks, and the lock all callers share; a linked checkout can have a different lock inode while Docker resource names stay global. For a disposable stack the project lets you rename, opt into CORTEX_COMPOSE_PROJECT_NAME through the launcher or Compose project option and use that name for inspection and cleanup. A project-required fixed name needs an authorized isolated daemon or verified exclusive use across all callers; never start or clean a stack another run owns or whose ownership is unknown.\n");
    }
    if tools.iter().any(|tool| {
        matches!(
            tool["name"].as_str(),
            Some(
                "plan_submit"
                    | "sprint_plan_submit"
                    | "sprint_revision_submit"
                    | "steer_plan"
                    | "handoff_retry"
            )
        )
    }) {
        text.push_str("\nIn new and revised plans, keep each owner restriction attached to the operation it governs. A failed sudo -n true preflight is a host observation, not an owner restriction. Preserve an explicit no-sudo restriction for its stated scope; when a later request needs privilege the restriction may cover, ask whether the restriction applies to that operation before assigning privileged work. A permitted privileged operation can use the owner's private sudo prompt.\n");
        text.push_str("\nKeep an external operation that is still progressing, with its identity and completed evidence, in the next plan or handoff. Give its observer the exact run identity and a verified status source that updates while the observer is idle; when observing needs only reads, plan it as read-only and keep notes in the private report, so review can run during the wait. Keep a compatible wait on its existing assignment, and reassign monitoring only when the observation route or required work changed.\n");
        text.push_str("\nTreat Docker availability in host preflight as daemon reachability. Plan Docker verification from the execution checkout's launcher and project rules, preferring an authorized separate stack with isolated ports, volumes, networks, paths and locks. Preserve a required fixed project name and establish exclusive use or an isolated daemon. A Compose label alone does not establish a live holder or a compatible status source.\n");
    }
    if tools.iter().any(|tool| tool["name"] == "external_job_wait") {
        text.push_str("\nObserving an existing external operation: Use external_job_wait for the verified source and exact run when its producer updates a supported status artifact on its own, then end the turn once Cortex confirms the wait. If the only evidence is an unsupported snapshot or would need you to keep polling, keep the observations and request a revised observation route. In-progress status alone is not a failure, and the producer's status is an observation, not verification.\n");
    }
    if tools.iter().any(|tool| tool["name"] == "list_route_options") {
        text.push_str("\nChoose the team, order and parallelism. Check list_route_options for MCP grants by role and checkout. Specify tools, scope and evidence. Workers confirm availability. On failure check prior outcomes, decide the next action and explain changed inputs. Retain valid work, scope review to changes and show evidence per requirement.\n");
    }
    let discovery = if engine == EngineKind::Claude {
        "`mcp__cortex__tools_discover`"
    } else {
        "`tools_discover`"
    };
    if tools.iter().any(|tool| tool["name"] == "project_read") {
        text.push_str("\nProject skills come only from the startup Project skills catalogue for this execution checkout (complete it with list_project_skills when the catalogue continues) and are read through read_skill; an empty catalogue means none are available. Never search for skills in the checkout, HOME, engine skill directories or other projects. If a skill request does not identify one published entry, or it is unclear whether to use or create a skill, ask one focused owner question. Use an explicitly selected bundled skill through its read_skill entry.\n");
    } else {
        text.push_str(
            "\nUse only the bundled skill entries available to this role through read_skill.\n",
        );
    }
    text.push_str(&format!(
        "\nUse {discovery} only for the Cortex server's tools. For external MCP tools, such as code indexes, use the engine's tool list or search if offered and the exact name advertised by the engine. Do not guess a tool name. If the code index offers no text search, search the task checkout with project_search (file contents) and project_glob (file names) where offered, otherwise with rg or grep through command_run where available; for other missing external tools, use authorized project reads where available. After a JSON parsing error, split a large edit into smaller changes.\n"
    ));
    if engine == EngineKind::Claude {
        text.push_str(CLAUDE_TOOL_NAMES);
    }
    if engine == EngineKind::OpenCode {
        text.push_str("\nIn OpenCode Code Mode, use the tool's advertised name and argument schema. Use the Cortex tools under `tools.cortex`. If native Shell is declined, continue through the tools advertised for this session.\n");
        if tools.iter().any(|tool| tool["name"] == "project_read") {
            text.push_str("Use `tools.cortex.project_read` for file contents.\n");
        }
        if tools.iter().any(|tool| tool["name"] == "project_search") {
            text.push_str("Use `tools.cortex.project_search` and `tools.cortex.project_glob` to search the project.\n");
        }
        if tools.iter().any(|tool| tool["name"] == "project_git") {
            text.push_str("Use `tools.cortex.project_git` for Git diagnostics.\n");
        }
        if tools.iter().any(|tool| tool["name"] == "command_run") {
            text.push_str("Use `tools.cortex.command_run` for authorized project commands.\n");
        }
        if tools.iter().any(|tool| tool["name"] == "result_submit") {
            text.push_str("Submit the worker result through `tools.cortex.result_submit`.\n");
        }
    }
    if engine == EngineKind::Codex {
        let start = text.len();
        text.push_str("\n# Cortex tool cheat sheet (code mode)\n\nDerived from this channel's served schemas. Required fields first in each object, ? marks optional fields. Call `await tools.mcp__cortex__<name>({...})`. Use tools_discover for missing signatures.\n\n");
        let mut tools = tools;
        let priority = [
            "tools_discover",
            "read_batch",
            "result_submit",
            "synthesis_submit",
            "command_run",
            "command_status",
            "external_job_wait",
            "project_read",
            "project_edit",
            "start_review",
            "start_verification",
            "plan_submit",
            "steer_plan",
            "steer_worker",
            crate::native_release_verification::TOOL,
            "read_skill",
        ];
        tools.sort_by_key(|t| {
            priority
                .iter()
                .position(|n| t["name"] == *n)
                .unwrap_or(priority.len())
        });
        // Reserve one line for every served name before budgeting any details.
        let name_bytes: usize = tools
            .iter()
            .map(|tool| "- \n".len() + tool["name"].as_str().unwrap().len())
            .sum();
        let mut detail_budget = CODE_MODE_SHEET_BUDGET
            .checked_sub(text.len() - start + name_bytes)
            .ok_or(CoreError::Refused("native_instructions_unavailable"))?;
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let mut details = format!(": {}", signature(&tool["inputSchema"]));
            let member_guidance = &tool["inputSchema"]["properties"]["calls"]["items"]
                ["properties"]["arguments"]["description"];
            if name == "read_batch" {
                if let Some(guidance) = member_guidance.as_str() {
                    details.push_str(&format!("\n  {guidance}"));
                }
            }
            if let Some(example) = tool["inputSchema"]["examples"].get(0) {
                details.push_str(&format!("\n  await tools.mcp__cortex__{name}({example})"));
            }
            text.push_str("- ");
            text.push_str(name);
            if details.len() <= detail_budget {
                detail_budget -= details.len();
                text.push_str(&details);
            }
            text.push('\n');
        }
    }
    if silent {
        text.push_str(TOOL_CALLS_ONLY_AGAIN);
    }
    Ok(text)
}
fn signature(schema: &Value) -> String {
    let required = schema["required"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let Some(properties) = schema["properties"].as_object() else {
        return "no fields".into();
    };
    let mut fields = properties
        .iter()
        .map(|(name, field)| {
            let optional = !required.iter().any(|v| v == name);
            let mark = if optional { "?" } else { "" };
            let detail = field_kind(field);
            let min = field
                .get("minimum")
                .or(field.get("minLength"))
                .or(field.get("minItems"));
            let max = field
                .get("maximum")
                .or(field.get("maxLength"))
                .or(field.get("maxItems"));
            let bounds = match (min, max) {
                (Some(lo), Some(hi)) => format!(" {lo}..{hi}"),
                (Some(lo), None) => format!(" >= {lo}"),
                (None, Some(hi)) => format!(" <= {hi}"),
                _ => String::new(),
            };
            // Schema titles qualify an array's conditional requirement or
            // identify the exact source of a required item field.
            let mut entry = format!("{name}{mark}={detail}{bounds}");
            if let Some(title) = field["title"].as_str() {
                entry.push_str(&format!(" ({title})"));
            }
            (optional, entry)
        })
        .collect::<Vec<_>>();
    // Keep short required fields visible before large nested object signatures.
    fields.sort_by_key(|(optional, text)| (*optional, if *optional { 0 } else { text.len() }));
    fields
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join(", ")
}

fn field_kind(field: &Value) -> String {
    // Object-level anyOf constraints refine the common fields. Their partial
    // schemas alone omit types, item enums and unrelated required fields.
    if field.get("properties").is_some() {
        format!("{{{}}}", signature(field))
    } else if let Some(alternatives) = field["anyOf"].as_array() {
        alternatives
            .iter()
            .map(field_kind)
            .collect::<Vec<_>>()
            .join(" | ")
    } else if let Some(items) = field.get("items") {
        // A flat array of enum values must not look like a nested array.
        // Keep JSON quoting for arbitrary strings and mixed-type enums.
        if let Some(values) = items["enum"].as_array() {
            let identifiers = values.iter().map(Value::as_str).collect::<Option<Vec<_>>>();
            if let Some(ids) = identifiers.filter(|ids| {
                !ids.is_empty()
                    && ids.iter().all(|id| {
                        !id.is_empty()
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    })
            }) {
                return format!("[{}]", ids.join("|"));
            }
        }
        format!("[{}]", field_kind(items))
    } else if let Some(values) = field.get("enum") {
        values.to_string()
    } else {
        field["type"].as_str().unwrap_or("value").to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn small_file_changes_use_the_writing_workers_project_tools() {
        let coordinator = catalogue("coordinator", None, None).unwrap();
        let writer = catalogue("worker", Some("worker-general"), Some("execution")).unwrap();
        for name in ["project_write", "project_edit", "project_mkdir"] {
            assert!(!coordinator.iter().any(|tool| tool["name"] == name));
            assert!(writer.iter().any(|tool| tool["name"] == name));
        }
        let guidance = "use plan_submit to assign a general worker";
        for engine in [EngineKind::Claude, EngineKind::Codex, EngineKind::OpenCode] {
            let prompt = compose("orchestrator", None, engine).unwrap();
            assert!(prompt.contains(guidance));
            assert!(prompt.contains("tools_discover lists only your channel"));
            let handoff = "When plan_submit returns PLAN_READY, end this turn immediately";
            assert!(prompt.contains(handoff));
            let steering = Some(cortex_core::lifecycle::steering::ACTIVE_STAGE);
            assert!(!compose("orchestrator", steering, engine)
                .unwrap()
                .contains(handoff));
            assert!(!compose("orchestrator", steering, engine)
                .unwrap()
                .contains(guidance));
        }
    }

    #[test]
    fn question_option_details_are_derived_from_the_worker_tool_schema() {
        let tools =
            schema::catalogue("worker", Some("worker-backend-dev"), Some("execution")).unwrap();
        let tool = tools.iter().find(|t| t["name"] == "ask_question").unwrap();
        let signature = signature(&tool["inputSchema"]);
        assert!(signature.contains("recommended?=integer 1..8"));
        assert!(signature.contains("recommended=integer 1..8"));
        assert_eq!(
            signature
                .matches("[string | {label=string >= 1, detail?=string >= 1}]")
                .count(),
            2
        );
    }
    #[test]
    fn external_observation_guidance_follows_the_served_catalogue() {
        for engine in [EngineKind::Claude, EngineKind::Codex] {
            let coordinator = compose("orchestrator", None, engine).unwrap();
            assert!(coordinator
                .contains("verified status source that updates while the observer is idle"));
            assert!(
                coordinator.contains("plan it as read-only and keep notes in the private report")
            );
            assert!(coordinator.contains("Keep a compatible wait on its existing assignment"));
            assert!(!coordinator.contains("Use external_job_wait for the verified source"));
            let worker = compose("worker-general", Some("execution"), engine).unwrap();
            assert!(worker.contains("Use external_job_wait for the verified source"));
            assert!(worker.contains("unsupported snapshot"));
            let consultant =
                compose("worker-senior-consultant", Some("execution"), engine).unwrap();
            assert!(!consultant.contains("Use external_job_wait for the verified source"));
        }
    }

    #[test]
    fn the_stable_instructions_leave_out_only_the_competency_modules() {
        for engine in [EngineKind::Claude, EngineKind::Codex, EngineKind::OpenCode] {
            let compose_with = |ids: &[&str]| {
                let mut text = compose("worker-general", Some("execution"), engine).unwrap();
                let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
                let modules = append_competencies(&mut text, &ids).unwrap();
                append(&mut text, "\n\nroute instructions");
                (text, modules)
            };
            let (backend, backend_modules) = compose_with(&["backend", "testing"]);
            let (frontend, frontend_modules) = compose_with(&["frontend"]);
            assert_ne!(backend, frontend);
            let stable = without_competencies(&backend, &backend_modules);
            assert_eq!(stable, without_competencies(&frontend, &frontend_modules));
            assert!(!stable.contains("## Competency:"));
            assert!(
                stable.ends_with("route instructions") || stable.contains("route instructions\n")
            );
            let sections = competency_sections(&frontend_modules);
            assert_eq!(sections.len(), 1);
            assert!(frontend.contains(&sections[0]));
        }
    }

    #[test]
    fn host_command_guidance_follows_the_served_catalogue() {
        for engine in [EngineKind::Claude, EngineKind::Codex] {
            for (name, stage, offered) in [
                ("worker-devops-engineer", Some("execution"), true),
                (
                    "orchestrator",
                    Some(cortex_core::lifecycle::steering::ACTIVE_STAGE),
                    false,
                ),
            ] {
                let instructions = compose(name, stage, engine).unwrap();
                assert_eq!(instructions.contains("needs outside_command"), offered);
                assert_eq!(
                    instructions.contains("private Password for sudo prompt"),
                    offered
                );
                if offered {
                    assert!(instructions.contains("sudo preflight result of password_needed"));
                    assert!(instructions.contains("When the task permits the privileged operation"));
                    assert!(instructions.contains("outside_command with plain sudo"));
                    assert!(instructions.contains("Keep passwords out of chat"));
                }
            }
        }
    }

    #[test]
    fn shared_compose_guidance_preserves_project_rules_and_uses_actual_checkout() {
        for engine in [EngineKind::Claude, EngineKind::Codex] {
            let worker = compose("worker-devops-engineer", Some("execution"), engine).unwrap();
            assert!(worker.contains("Compose files from the actual execution checkout"));
            assert!(worker.contains("opt into CORTEX_COMPOSE_PROJECT_NAME"));
            assert!(worker.contains("different lock inode while Docker resource names stay global"));
            assert!(worker.contains("verified exclusive use across all callers"));

            let coordinator = compose("orchestrator", None, engine).unwrap();
            assert!(coordinator
                .contains("Docker availability in host preflight as daemon reachability"));
            assert!(coordinator.contains("Preserve a required fixed project name"));
            assert!(coordinator.contains("A Compose label alone does not establish a live holder"));
        }
    }

    #[test]
    fn plan_guidance_preserves_owner_restrictions_and_separates_sudo_preflight() {
        for engine in [EngineKind::Claude, EngineKind::Codex] {
            for stage in [None, Some(cortex_core::lifecycle::steering::ACTIVE_STAGE)] {
                let instructions = compose("orchestrator", stage, engine).unwrap();
                assert!(instructions
                    .contains("keep each owner restriction attached to the operation it governs"));
                assert!(
                    instructions.contains("A failed sudo -n true preflight is a host observation")
                );
                assert!(instructions
                    .contains("Preserve an explicit no-sudo restriction for its stated scope"));
                assert!(
                    instructions.contains("ask whether the restriction applies to that operation")
                );
            }
            let worker = compose("worker-devops-engineer", Some("execution"), engine).unwrap();
            assert!(!worker
                .contains("keep each owner restriction attached to the operation it governs"));
        }
    }

    #[test]
    fn worker_instructions_keep_cross_call_evidence_in_authorized_checkout() {
        for engine in [EngineKind::Claude, EngineKind::Codex] {
            let instructions = compose("worker-general", Some("execution"), engine).unwrap();
            assert!(instructions.contains("same invocation-scoped"));
            assert!(instructions.contains("If another call needs to read a generated file"));
            assert!(instructions.contains("retain its project-relative path"));
        }
    }
    #[test]
    fn every_profile_and_required_skill_is_embedded_and_scoped() {
        assert_eq!(bundle().profiles.len(), 6); // five worker bases plus coordinator
        for (name, p) in &bundle().profiles {
            let text = compose(name, Some("execution"), EngineKind::Codex).unwrap();
            assert!(text.starts_with(p.body.trim()));
            assert!(!text.contains("END OF COMPLETE CORTEX"));
            if name.starts_with("worker-") {
                assert!(
                    text.contains("authored communication in English, including visible"),
                    "{name}"
                );
                assert!(!text.contains("user_question_language"), "{name}");
            }
            for skill in &p.skills {
                assert!(!read_skill(name, skill).unwrap().trim().is_empty());
            }
        }
        assert!(compose("../orchestrator", None, EngineKind::Codex).is_err());
        assert!(read_skill("worker-general", "coordinator-communication").is_err());
        assert!(read_skill("worker-general", "design-colors").is_err());
        assert!(read_skill("worker-ux-designer", "design-colors").is_ok());
        assert!(read_skill("worker-senior-consultant", "tool-discipline-worker").is_err());
        assert!(read_skill("worker-explorer", "skill-authoring").is_err());
    }

    #[test]
    fn editorial_self_check_is_inlined_for_coordinator_and_all_workers() {
        for engine in [EngineKind::Claude, EngineKind::Codex, EngineKind::OpenCode] {
            for name in bundle().profiles.keys() {
                let text = compose(name, Some("execution"), engine).unwrap();
                assert!(
                    text.contains(
                        "Apply this judgment while writing or revising human-facing content"
                    ),
                    "{name} {engine:?}"
                );
                assert!(
                    text.contains("In review-only work, give located, actionable findings"),
                    "{name} {engine:?}"
                );
                assert!(read_skill(name, "editorial-self-check").is_ok(), "{name}");
            }
        }
    }

    #[test]
    fn competency_sources_match_plan_validation_and_preserve_the_closing_directive() {
        let ids = cortex_core::lifecycle::plan::COMPETENCIES;
        assert_eq!(
            bundle()
                .competencies
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ids
        );
        let mut text = compose("worker-explorer", Some("execution"), EngineKind::Claude).unwrap();
        append_competencies(&mut text, &["database".to_owned()]).unwrap();
        assert!(text.contains("## Competency: database"));
        assert!(text.contains("lock duration and query plans"));
        assert!(!text.contains("## Competency: security"));
        assert!(text.ends_with(TOOL_CALLS_ONLY_AGAIN));
        assert!(append_competencies(&mut text, &["unknown".to_owned()]).is_err());
    }
    #[test]
    fn skill_selection_guidance_uses_checkout_catalogue_and_role_boundary() {
        for engine in [EngineKind::Claude, EngineKind::Codex, EngineKind::OpenCode] {
            for (name, stage) in [
                ("orchestrator", None),
                ("worker-general", Some("execution")),
            ] {
                let instructions = compose(name, stage, engine).unwrap();
                assert!(
                    instructions.contains("Project skills catalogue for this execution checkout")
                );
                assert!(instructions.contains("Never search for skills in the checkout, HOME"));
                assert!(instructions.contains("ask one focused owner question"));
                assert!(instructions.contains("explicitly selected bundled skill"));
            }
            let consultant =
                compose("worker-senior-consultant", Some("execution"), engine).unwrap();
            assert!(
                consultant.contains("Use only the bundled skill entries available to this role")
            );
            assert!(!consultant.contains("Project skills catalogue for this execution checkout"));
        }
    }

    #[test]
    fn owner_language_reminder_is_only_in_coordinator_instructions() {
        let reminder = "Use the current selection only for prose in the coordinator chat feed";
        for engine in [EngineKind::Claude, EngineKind::Codex, EngineKind::OpenCode] {
            for (name, stage, expected) in [
                ("orchestrator", None, true),
                (
                    "orchestrator",
                    Some(cortex_core::lifecycle::steering::ACTIVE_STAGE),
                    true,
                ),
                ("worker-backend-dev", Some("execution"), false),
                ("worker-code-reviewer", Some("review"), false),
                ("worker-senior-consultant", Some("execution"), false),
            ] {
                let instructions = compose(name, stage, engine).unwrap();
                assert_eq!(
                    instructions.contains(reminder),
                    expected,
                    "{name} {stage:?} {engine:?}",
                );
            }
        }
    }
    #[test]
    fn coordinator_does_not_promote_worker_hypotheses_into_owner_constraints() {
        let instructions = compose("orchestrator", None, EngineKind::Codex).unwrap();
        assert!(instructions.contains("Keep owner constraints separate from worker hypotheses"));
        assert!(instructions.contains("Do not promote a worker's requested prerequisite"));
        assert!(instructions.contains("do not repeat the same question or invent an account-wide"));
    }
    #[test]
    fn russian_chat_directive_keeps_publications_english_without_owner_approval() {
        let directive = coordinator_language_directive("ru");
        assert!(directive
            .contains("Use Russian only for your prose in the owner’s coordinator chat feed"));
        assert!(directive.contains("Write everything outside the feed in English"));
        assert!(directive
            .contains("English publication is mandatory: do not ask the owner to approve it."));
    }

    /// A refused tool call is corrected and repeated silently; the owner never reads
    /// "Removing work_kind and retrying". Every coordinator prompt and the coordinator
    /// profile say so.
    #[test]
    fn coordinator_is_told_to_correct_a_refused_call_without_chat_prose() {
        for language in ["en", "ru"] {
            let directive = coordinator_language_directive(language);
            assert!(directive.contains(TOOL_ERROR_SILENCE), "{language}");
        }
        assert!(TOOL_ERROR_SILENCE.contains("write no chat text about it"));
        let coordinator = compose("orchestrator", None, EngineKind::Claude).unwrap();
        assert!(coordinator.contains("A refused or failed tool call is not news for the owner"));
        assert!(coordinator.contains("every plan outcome is covered by a task's `delivers`"));
    }

    /// Claude reports a bare Cortex name as an unavailable tool: its sessions are told the
    /// callable form, other engines are not.
    #[test]
    fn only_claude_sessions_are_told_the_full_callable_tool_name() {
        for (name, stage) in [
            ("worker-backend-dev", Some("execution")),
            ("worker-code-reviewer", Some("review")),
            ("orchestrator", None),
        ] {
            let claude = compose(name, stage, EngineKind::Claude).unwrap();
            assert!(
                claude.contains("full engine name `mcp__cortex__<name>`")
                    && claude.contains("The bare name is not callable"),
                "{name}"
            );
            for other in [EngineKind::Codex, EngineKind::OpenCode] {
                assert!(
                    !compose(name, stage, other)
                        .unwrap()
                        .contains("full engine name"),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn only_claude_execution_and_review_specialists_receive_the_tool_calls_only_rule() {
        for (name, stage, engine, expected) in [
            (
                "worker-backend-dev",
                Some("execution"),
                EngineKind::Claude,
                true,
            ),
            (
                "worker-code-reviewer",
                Some("review"),
                EngineKind::Claude,
                true,
            ),
            ("orchestrator", None, EngineKind::Claude, false),
            (
                "worker-senior-consultant",
                Some("execution"),
                EngineKind::Claude,
                false,
            ),
            ("worker-backend-dev", None, EngineKind::Claude, false),
            (
                "worker-backend-dev",
                Some("execution"),
                EngineKind::Codex,
                false,
            ),
            (
                "worker-backend-dev",
                Some("execution"),
                EngineKind::OpenCode,
                false,
            ),
        ] {
            let text = compose(name, stage, engine).unwrap();
            let label = format!("{name} {stage:?} {engine:?}");
            // First and last text of the prompt, nowhere else.
            assert_eq!(text.starts_with(TOOL_CALLS_ONLY), expected, "{label}");
            assert_eq!(text.ends_with(TOOL_CALLS_ONLY_AGAIN), expected, "{label}");
            assert_eq!(
                text.matches("# Output rule: tool calls only").count(),
                if expected { 2 } else { 0 },
                "{label}"
            );
            // No retained instruction asks a silent worker for interim progress text.
            assert!(!expected || !text.contains("English: progress,"), "{label}");
            for preset in [
                "give short updates",
                "Brief is good",
                "say in a sentence what you're about to do",
            ] {
                assert!(!text.contains(preset), "{label}: {preset}");
            }
            // Parts the session adds later keep the closing rule last.
            let mut later = text.clone();
            append(&mut later, "\n\nRoute note.");
            assert!(later.contains("Route note."), "{label}");
            assert_eq!(later.ends_with(TOOL_CALLS_ONLY_AGAIN), expected, "{label}");
        }
    }
    /// Every tool any catalogue advertises has a handler, and every Cortex tool
    /// name the shipped profiles and skills mention is one a role is served.
    #[test]
    fn advertised_tools_are_handled_and_instructions_name_only_served_tools() {
        let snapshot: Value =
            serde_json::from_str(include_str!("../../cortex-engine/schema/tools.json")).unwrap();
        // Every catalogued tool, read_batch included, has a handler: no exception.
        let mut served = std::collections::BTreeSet::new();
        for key in snapshot["catalogues"].as_object().unwrap().keys() {
            let p: Vec<_> = key.split('|').collect();
            let stage = if p[2].is_empty() { None } else { Some(p[2]) };
            for tool in schema::catalogue(p[0], (!p[1].is_empty()).then_some(p[1]), stage).unwrap()
            {
                let name = tool["name"].as_str().unwrap().to_owned();
                // result_submit is served only to execution and review stages.
                let handled = supports(stage.or(Some("execution")), &name);
                assert!(handled, "{key} advertises {name} without a handler");
                served.insert(name);
            }
        }
        // Names that were Cortex tools once and are no longer served to any role.
        let retired = ["read_diagnostics"];
        let names = regex::Regex::new(r"\b[a-z]+(?:_[a-z]+)+\b").unwrap();
        let mut texts: Vec<(String, &str)> = bundle()
            .profiles
            .iter()
            .map(|(n, p)| (format!("profile {n}"), p.body.as_str()))
            .collect();
        texts.extend(
            bundle()
                .skills
                .iter()
                .map(|(n, s)| (format!("skill {n}"), s.as_str())),
        );
        for (source, text) in texts {
            for found in names.find_iter(text) {
                assert!(
                    !retired.contains(&found.as_str()),
                    "{source} names retired tool {}",
                    found.as_str()
                );
            }
        }
        for name in [
            "task_get_context",
            "read_capsule",
            "project_skill_link",
            "check_preflight",
            "external_job_wait",
            "read_batch",
        ] {
            assert!(served.contains(name), "{name}");
        }
        assert!(!served.iter().any(|n| retired.contains(&n.as_str())));
    }
    #[test]
    fn cheat_sheet_matches_served_tools_and_only_codex_receives_it() {
        let coordinator = compose("orchestrator", None, EngineKind::Codex).unwrap();
        let sheet = coordinator
            .split("# Cortex tool cheat sheet")
            .nth(1)
            .unwrap();
        assert!(sheet.contains("- read_batch:"));
        assert!(sheet.contains("inputSchema.properties.calls.items.allOf"));
        assert!(sheet.contains("await tools.mcp__cortex__read_batch("));
        assert!(sheet.contains("- plan_submit:"));
        let synthesis = sheet
            .lines()
            .find(|line| line.starts_with("- synthesis_submit:"))
            .unwrap();
        assert!(!synthesis.contains("request_key"));
        assert!(synthesis.contains("required_not_verified"));
        assert!(synthesis.contains("including on the first call"));
        assert!(synthesis.contains("item=string"));
        let plan = sheet
            .lines()
            .find(|line| line.starts_with("- plan_submit:"))
            .unwrap();
        assert!(plan.contains("verification=[[string]]"));
        let tools = catalogue("coordinator", None, None).unwrap();
        let schema = &tools.iter().find(|t| t["name"] == "plan_submit").unwrap()["inputSchema"];
        let ids = schema["properties"]["plan"]["properties"]["tasks"]["items"]["properties"]
            ["competencies"]["items"]["enum"]
            .as_array()
            .unwrap();
        let choices = ids
            .iter()
            .map(|id| id.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("|");
        assert!(plan.contains(&format!("competencies=[{choices}]")));
        assert!(plan.contains("base_sufficiency_reason?=string >= 1"));
        assert!(plan.contains("required for competencies=[]"));
        assert!(plan.contains("objective=string"));
        assert!(plan.contains("Technical writing uses documentation"));
        assert!(plan.find("verification=").unwrap() < plan.find("tasks=").unwrap());
        assert!(sheet.contains(r#""priority":1"#));
        assert!(sheet.contains(r#"execution_mode?=["fast","collaborative","deep"]"#));
        assert!(sheet.contains("- release_verification_set:"));
        assert!(sheet.contains("- read_skill:"));
        assert!(!sheet.contains("- result_submit:"));
        assert!(!sheet.contains("- command_run:"));
        let live = compose(
            "orchestrator",
            Some(cortex_core::lifecycle::steering::ACTIVE_STAGE),
            EngineKind::Codex,
        )
        .unwrap();
        let live = live.split("# Cortex tool cheat sheet").nth(1).unwrap();
        assert!(live.contains("- steer_plan:") && live.contains("- steer_worker:"));
        assert!(!live.contains("- plan_submit:") && !live.contains("- replan_request:"));
        assert!(!live.contains("- command_run:") && !live.contains("- answer_submit:"));
        assert!(!live.contains("- release_verification_set:"));
        assert!(
            live.contains("upsert_tasks")
                && live.contains("cancel_tasks")
                && live.contains("add_outcomes")
        );
        let worker = compose("worker-general", Some("execution"), EngineKind::Codex).unwrap();
        assert!(worker.contains("- result_submit:"));
        let result = worker
            .lines()
            .find(|line| line.starts_with("- result_submit:"))
            .unwrap();
        assert!(result.find("checks=").unwrap() < result.find("assignment_outcome?=").unwrap());
        assert!(result.contains("expected_exit_code?=integer 0..255"));
        assert!(!result.contains("goal_coverage"));
        let reviewer = compose("worker-code-reviewer", Some("review"), EngineKind::Codex).unwrap();
        let review = reviewer
            .lines()
            .find(|line| line.starts_with("- result_submit:"))
            .unwrap();
        assert!(review.contains("Required on APPROVE"));
        assert!(review.contains("goal.outcomes"));
        assert!(review.contains("none for node or sprint plan reviews"));
        for line in [result, review] {
            assert!(line.contains(
                "passed/failed require this attempt's command_run or outside_command tool_call_ref"
            ));
            assert!(line.contains("project_read and manual observations in the report"));
            assert!(line.contains("Keep blocked checks with blockers"));
            assert!(line.contains("tool_call_ref?=string 1..128 (Never empty"));
            assert!(line.contains("For project_read alone use checks=[]"));
        }
        assert!(worker.contains("- external_job_wait:"));
        let mobile = compose("worker-mobile-dev", Some("execution"), EngineKind::Codex).unwrap();
        let marker = "\n# Cortex tool cheat sheet (code mode)";
        let (_, mobile) = mobile.split_once(marker).unwrap();
        assert!(marker.len() + mobile.len() <= CODE_MODE_SHEET_BUDGET);
        assert!(mobile
            .lines()
            .any(|line| line == "- write_report" || line.starts_with("- write_report: ")));
        assert!(!coordinator.contains("external_job_wait"));
        let consultant = compose(
            "worker-senior-consultant",
            Some("execution"),
            EngineKind::Codex,
        )
        .unwrap();
        assert!(!consultant.contains("external_job_wait"));
        assert!(!compose("worker-general", None, EngineKind::Claude)
            .unwrap()
            .contains("# Cortex tool cheat sheet"));
        let s = signature(
            &serde_json::json!({"required":["n"],"properties":{"n":{"type":"integer","minimum":1,"maximum":3},"choice":{"enum":["a","b"]}}}),
        );
        assert!(s.contains("n=") && s.contains("1..3") && s.contains("choice?="));
    }

    /// Session-start instructions stay small: before the 2026-12 prompt audit a Codex
    /// worker started with about 39,000 characters of role instructions. A part that
    /// grows past these bounds should replace text, not add to it. The test prints the
    /// measured sizes (`--nocapture`) together with the served tool descriptions.
    #[test]
    fn startup_instructions_stay_within_budget() {
        for (name, stage, other_budget, codex_budget) in [
            ("orchestrator", None, 16_500, 22_500),
            ("worker-general", Some("execution"), 17_000, 22_000),
            ("worker-explorer", Some("execution"), 17_000, 22_000),
            ("worker-code-reviewer", Some("review"), 17_500, 22_000),
            (
                "worker-build-verification",
                Some("execution"),
                17_000,
                22_000,
            ),
            (
                "worker-senior-consultant",
                Some("execution"),
                10_000,
                14_000,
            ),
        ] {
            let role = if name == "orchestrator" {
                "coordinator"
            } else {
                "worker"
            };
            let tools: Vec<Value> =
                schema::catalogue(role, (role == "worker").then_some(name), stage)
                    .unwrap()
                    .into_iter()
                    .filter(|t| supports(stage, t["name"].as_str().unwrap_or("")))
                    .collect();
            let tool_json: usize = tools.iter().map(|t| t.to_string().chars().count()).sum();
            for engine in [EngineKind::Claude, EngineKind::Codex, EngineKind::OpenCode] {
                let size = compose(name, stage, engine).unwrap().chars().count();
                println!("{name} {stage:?} {engine:?}: instructions={size} tool_json={tool_json}");
                let budget = if engine == EngineKind::Codex {
                    codex_budget
                } else {
                    other_budget
                };
                assert!(size <= budget, "{name} {engine:?}: {size} > {budget}");
            }
        }
    }
}
