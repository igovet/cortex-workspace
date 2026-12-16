//! Instruction composer (pure over `Resources`): builds the system prompt of a session from the
//! role skill, competency modules, engine paragraph, capability boundary and language directive.
use cortex_store::Resources;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Claude,
    Codex,
    OpenCode,
}

impl Engine {
    /// Engine names as used in routing/connections (`claude-agent-acp`, `codex-acp`, `opencode`).
    pub fn from_name(name: &str) -> Option<Engine> {
        match name {
            "claude-agent-acp" | "claude" => Some(Engine::Claude),
            "codex-acp" | "codex" => Some(Engine::Codex),
            "opencode" => Some(Engine::OpenCode),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ComposeError {
    #[error("unknown profile `{0}`")]
    UnknownProfile(String),
    #[error("instructions unavailable for `{0}`")]
    Unavailable(String),
    #[error("competency `{0}` unavailable")]
    Competency(String),
}

pub const WORKER_LANGUAGE_DIRECTIVE: &str = "Worker communication language: English. Write all worker-authored text in English, including visible analysis, \
progress, reports, review findings, questions and options, summaries and final responses. This applies after every \
continuation. Preserve exact source quotations and data, and follow the required language for project artifacts.";

/// Runtime no-stop policy appended to every coordinator prompt.
pub const COORDINATOR_NOTE: &str = "Runtime no-stop policy: the runtime owns recovery and cooldowns. Do not ask the owner to choose recovery mechanics for a technical stop. Diagnose its evidence and submit a changed repair approach through the offered recovery tool. When the actual work requires the owner's decision, ask a structured question naming the blocker and the available actions. Keep working on everything the answer does not block. When the runtime reports effects with an unknown outcome, re-verify them from the files, Git state and receipts before redoing them. Never waive required review or verification.";

const TOOL_ERROR_SILENCE: &str = "When a tool reply is an error, write no chat text about it: correct the call from the reply's field, hint and next, and call the tool again at once.";

const TOOL_CALLS_ONLY: &str = "# Output rule: tool calls only\n\nThis session is a delegated Cortex worker. While work remains, respond only with tool calls: no plan, announcement, progress note, finding or summary as assistant text. Nobody reads that text; the runtime only records it. Findings, decisions, risks and the report go into tool arguments (`result_submit` or an owned report draft), and a genuine owner question goes through `ask_question`. After the final tool call, end the turn without text, or with at most one short sentence.\n\n";
const TOOL_CALLS_ONLY_AGAIN: &str = "\n# Output rule: tool calls only (repeated)\n\nWhile work remains, respond only with tool calls. Everything goes into tool arguments. After the final tool call, end without text, or with one short sentence at most.\n";

const CLAUDE_TOOL_NAMES: &str = "\nCall every Cortex tool by its full engine name `mcp__cortex__<name>`, for example `mcp__cortex__project_edit`. The bare name is not callable on this engine.\n";
const OPENCODE_TOOLS: &str = "\nIn OpenCode, use the tool's advertised name and argument schema. The Cortex tools live under the `cortex` server (`cortex_<name>`). If a native tool is declined, continue through the tools advertised for this session.\n";
const CODEX_TOOLS: &str = "\nIn Codex, call Cortex tools through the `cortex` MCP server using each tool's advertised name and schema (`tools.mcp__cortex__<name>` in code mode). Use `tools_discover` for missing signatures.\n";

const COORDINATOR_BOUNDARY: &str = "\n## Native capability boundary\n\nYou have no native shell, edit or file tools: native engine mutations are disabled. Call only the Cortex tools advertised on this channel; never substitute native engine mutations or invented receipts. For even a single file or directory change, use `plan_submit` to assign a general worker the authorized paths and a check. When `plan_submit` is accepted, end this turn immediately so Cortex can start the assignments. To answer without work call `answer_submit`; to ask the owner call `ask_question` and end the turn; at reconciliation call `synthesis_submit`.\n";
const WORKER_BOUNDARY: &str = "\n## Native capability boundary\n\nYou have no native shell, edit or file tools: native engine mutations are disabled. Only the Cortex tools advertised on this channel are available (project reads, edits, commands, reports, `result_submit`). Report a missing capability; never replace it with native engine mutations or invented receipts. Finish by calling `result_submit`.\n";

pub fn coordinator_language_directive(language: &str) -> String {
    let selected = if language == "ru" { "Russian" } else { "English" };
    format!(
        "Owner-selected response language: {language}. Use {selected} only for your prose in the owner's coordinator chat feed: messages and progress, \
result clarifications, questions and their topics and choices, and final answers and any unresolved verification descriptions. Write that prose directly in \
{selected} on every turn, even after reading material in another language. Write everything outside the feed in English, including plans, worker briefs and \
all report titles, summaries and bodies. Preserve exact commands and arguments, paths, identifiers and source quotations. {TOOL_ERROR_SILENCE}"
    )
}

/// Body of a skill without its YAML frontmatter.
pub fn strip_frontmatter(text: &str) -> &str {
    let t = text.trim_start_matches('\u{feff}');
    if let Some(rest) = t.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            return rest[end + 4..].trim_start_matches(['\r', '\n']);
        }
    }
    t
}

fn engine_paragraph(engine: Engine) -> &'static str {
    match engine {
        Engine::Claude => CLAUDE_TOOL_NAMES,
        Engine::Codex => CODEX_TOOLS,
        Engine::OpenCode => OPENCODE_TOOLS,
    }
}

/// `profile_name`: `orchestrator` or `worker-<profile>` (skill `skills/<name>/SKILL.md`).
/// `stage`: `planning`, `execution`, `review`, ... `language`: `ru`/`en` from defaults.json.
pub fn compose(
    resources: &Resources,
    profile_name: &str,
    stage: &str,
    engine: Engine,
    competencies: &[String],
    language: &str,
) -> Result<String, ComposeError> {
    let coordinator = profile_name == "orchestrator";
    if !coordinator && !profile_name.starts_with("worker-") {
        return Err(ComposeError::UnknownProfile(profile_name.into()));
    }
    let skill = resources.skill(profile_name).map_err(|_| ComposeError::UnknownProfile(profile_name.into()))?;
    let body = strip_frontmatter(&skill);
    if body.trim().is_empty() {
        return Err(ComposeError::Unavailable(profile_name.into()));
    }
    let silent = engine == Engine::Claude
        && !coordinator
        && profile_name != "worker-senior-consultant"
        && matches!(stage, "execution" | "review");

    let mut text = String::new();
    if silent {
        text.push_str(TOOL_CALLS_ONLY);
    }
    text.push_str(body);
    if !body.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(if coordinator { COORDINATOR_BOUNDARY } else { WORKER_BOUNDARY });
    text.push_str(engine_paragraph(engine));
    text.push_str("\n## Language\n\n");
    if coordinator {
        text.push_str(&coordinator_language_directive(language));
        text.push_str("\n\n");
        text.push_str(COORDINATOR_NOTE);
        text.push('\n');
    } else {
        text.push_str(WORKER_LANGUAGE_DIRECTIVE);
        text.push('\n');
    }
    for id in competencies {
        let c = resources.competency(id).map_err(|_| ComposeError::Competency(id.clone()))?;
        text.push_str(&format!("\n\n## Competency: {id}\n\n{}\n", c.trim_end()));
    }
    if silent {
        text.push_str(TOOL_CALLS_ONLY_AGAIN);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo() -> Resources {
        Resources::from_dirs(vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources")])
    }
    fn fixture() -> (tempfile::TempDir, Resources) {
        let d = tempfile::tempdir().unwrap();
        let w = |rel: &str, body: &str| {
            let p = d.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        w("skills/orchestrator/SKILL.md", "---\nname: orchestrator\n---\n# COORD BODY\n");
        w("skills/worker-general/SKILL.md", "---\nname: x\n---\n# GENERAL BODY\n");
        w("skills/worker-senior-consultant/SKILL.md", "# CONSULT\n");
        w("agents/competencies/testing.md", "TESTING MODULE\n");
        w("agents/competencies/backend.md", "BACKEND MODULE\n");
        let r = Resources::from_dirs(vec![d.path().to_path_buf()]);
        (d, r)
    }

    #[test]
    fn frontmatter_is_stripped() {
        assert_eq!(strip_frontmatter("---\na: b\n---\nbody"), "body");
        assert_eq!(strip_frontmatter("no front"), "no front");
    }

    #[test]
    fn coordinator_has_skill_note_boundary_and_language() {
        let (_d, r) = fixture();
        let t = compose(&r, "orchestrator", "planning", Engine::Claude, &[], "ru").unwrap();
        assert!(t.contains("# COORD BODY") && !t.contains("name: orchestrator"));
        assert!(t.contains("Runtime no-stop policy"));
        assert!(t.contains("Native capability boundary") && t.contains("no native shell"));
        assert!(t.contains("Owner-selected response language: ru. Use Russian"));
        assert!(!t.contains("tool calls only"), "coordinator is not silenced");
    }

    #[test]
    fn worker_has_competencies_in_order_and_english_directive() {
        let (_d, r) = fixture();
        let t = compose(&r, "worker-general", "execution", Engine::OpenCode, &["testing".into(), "backend".into()], "ru").unwrap();
        assert!(t.contains("# GENERAL BODY"));
        assert!(t.contains("Worker communication language: English"));
        assert!(!t.contains("Owner-selected response language"));
        let (a, b) = (t.find("## Competency: testing").unwrap(), t.find("## Competency: backend").unwrap());
        assert!(a < b);
        assert!(t.contains("TESTING MODULE") && t.contains("BACKEND MODULE"));
        assert!(t.contains("no native shell"));
    }

    #[test]
    fn engine_paragraphs() {
        let (_d, r) = fixture();
        let c = compose(&r, "worker-general", "execution", Engine::Claude, &[], "en").unwrap();
        assert!(c.contains("mcp__cortex__<name>"));
        assert!(c.starts_with("# Output rule: tool calls only") && c.trim_end().ends_with("one short sentence at most."));
        let x = compose(&r, "worker-general", "execution", Engine::Codex, &[], "en").unwrap();
        assert!(x.contains("Codex") && !x.contains("Output rule"));
        let o = compose(&r, "worker-general", "execution", Engine::OpenCode, &[], "en").unwrap();
        assert!(o.contains("OpenCode"));
        let consult = compose(&r, "worker-senior-consultant", "execution", Engine::Claude, &[], "en").unwrap();
        assert!(!consult.contains("Output rule"));
    }

    #[test]
    fn errors() {
        let (_d, r) = fixture();
        assert_eq!(compose(&r, "nope", "x", Engine::Claude, &[], "en"), Err(ComposeError::UnknownProfile("nope".into())));
        assert_eq!(compose(&r, "worker-missing", "x", Engine::Claude, &[], "en"), Err(ComposeError::UnknownProfile("worker-missing".into())));
        assert_eq!(
            compose(&r, "worker-general", "execution", Engine::Claude, &["../x".into()], "en"),
            Err(ComposeError::Competency("../x".into()))
        );
    }

    #[test]
    fn engine_names() {
        assert_eq!(Engine::from_name("claude-agent-acp"), Some(Engine::Claude));
        assert_eq!(Engine::from_name("codex-acp"), Some(Engine::Codex));
        assert_eq!(Engine::from_name("opencode"), Some(Engine::OpenCode));
        assert_eq!(Engine::from_name("x"), None);
    }

    #[test]
    fn bundled_resources_compose_for_every_profile() {
        let r = repo();
        compose(&r, "orchestrator", "planning", Engine::Claude, &[], "ru").unwrap();
        for p in ["worker-general", "worker-explorer", "worker-code-reviewer", "worker-build-verification", "worker-senior-consultant"] {
            let t = compose(&r, p, "execution", Engine::Codex, &["testing".into()], "en").unwrap();
            assert!(t.len() > 500, "{p}");
        }
    }

    // ---- characterization tests (coverage audit)

    #[test]
    fn characterizes_every_engine_gets_its_own_tool_naming_paragraph_for_the_coordinator() {
        let (_d, r) = fixture();
        let claude = compose(&r, "orchestrator", "planning", Engine::Claude, &[], "en").unwrap();
        let codex = compose(&r, "orchestrator", "planning", Engine::Codex, &[], "en").unwrap();
        let opencode = compose(&r, "orchestrator", "planning", Engine::OpenCode, &[], "en").unwrap();
        assert!(claude.contains("mcp__cortex__<name>") && !claude.contains("In Codex") && !claude.contains("In OpenCode"));
        assert!(codex.contains("In Codex") && !codex.contains("mcp__cortex__<name>`, for example"));
        assert!(opencode.contains("In OpenCode") && opencode.contains("cortex_<name>"));
        for t in [&claude, &codex, &opencode] {
            assert!(!t.contains("Output rule"), "the coordinator is never silenced");
            assert!(t.contains("Owner-selected response language: en. Use English"));
        }
    }

    #[test]
    fn characterizes_tool_calls_only_applies_to_claude_workers_in_execution_and_review_only() {
        let (_d, r) = fixture();
        let silent = |profile: &str, stage: &str, e: Engine| compose(&r, profile, stage, e, &[], "en").unwrap().contains("Output rule: tool calls only");
        assert!(silent("worker-general", "execution", Engine::Claude));
        assert!(silent("worker-general", "review", Engine::Claude));
        assert!(!silent("worker-general", "planning", Engine::Claude), "other stages talk");
        assert!(!silent("worker-general", "execution", Engine::Codex));
        assert!(!silent("worker-general", "execution", Engine::OpenCode));
        assert!(!silent("worker-senior-consultant", "execution", Engine::Claude), "the consultant answers in prose");
    }

    #[test]
    fn characterizes_language_directive_is_russian_only_for_ru() {
        assert!(coordinator_language_directive("ru").contains("Use Russian only"));
        assert!(coordinator_language_directive("en").contains("Use English only"));
        assert!(coordinator_language_directive("de").contains("Use English only"), "unknown languages fall back to English");
        assert!(coordinator_language_directive("ru").contains("Owner-selected response language: ru"));
    }

    #[test]
    fn characterizes_engine_aliases_and_empty_skill_bodies() {
        assert_eq!(Engine::from_name("claude"), Some(Engine::Claude));
        assert_eq!(Engine::from_name("codex"), Some(Engine::Codex));
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("skills/worker-general/SKILL.md");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "---\nname: x\n---\n   \n").unwrap();
        let r = Resources::from_dirs(vec![d.path().to_path_buf()]);
        assert_eq!(compose(&r, "worker-general", "execution", Engine::Claude, &[], "en"), Err(ComposeError::Unavailable("worker-general".into())));
    }

    #[test]
    fn characterizes_competencies_are_appended_after_the_language_section_and_before_the_closing_rule() {
        let (_d, r) = fixture();
        let t = compose(&r, "worker-general", "execution", Engine::Claude, &["testing".into()], "en").unwrap();
        let (lang, comp, again) = (t.find("## Language").unwrap(), t.find("## Competency: testing").unwrap(), t.rfind("Output rule: tool calls only (repeated)").unwrap());
        assert!(lang < comp && comp < again);
        assert!(t.contains("# GENERAL BODY") && t.find("# GENERAL BODY").unwrap() < lang);
    }
}
