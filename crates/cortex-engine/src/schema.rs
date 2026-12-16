//! Advertised contracts are data, not profile prose. Snapshot of the Python oracle.
//! Sources: src/cortex_runtime/channeled_tools.py:25-27,
//! delegation/mcp_tools.py:755-797 and tool_read_api.py:66-96.
use crate::{Error, Result};
use serde_json::{json, Value};
use std::sync::OnceLock;
fn snapshot() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("../schema/tools.json")).expect("embedded schema")
    })
}
/// Appended to the `argv` property of `command_run` and `outside_command`: several small
/// inspections are one call, and an unchanged repeat is answered without its output.
pub const BATCH_COMMANDS_NOTE: &str = "Several small inspection commands (git status, git log, ls, cat, grep, wc) that are not a result_submit check can be one call, for example [\"sh\",\"-c\",\"git status --short; git log --oneline -5; ls src\"], which returns their combined output in one round trip; plan the inspections you need before running them. A repeated read-only inspection (git status/log/diff/show, ls, cat, grep, wc and similar) in this attempt whose output is unchanged is answered with a short unchanged notice instead of the output (exit_code and tool_call_ref stay).";
static NESTED_SANDBOX: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// Record the host's observed nested-sandbox capability (the status of the service's
/// `nested_sandbox` preflight fact): `available`, `denied` or `not_installed`; any
/// other status leaves it unobserved.
pub fn set_nested_sandbox(status: &str) {
    let code = match status {
        "available" => 1,
        "denied" => 2,
        "not_installed" => 3,
        _ => 0,
    };
    NESTED_SANDBOX.store(code, std::sync::atomic::Ordering::Relaxed);
}
/// The observed capability (`unobserved`, `available`, `denied` or `not_installed`).
pub fn nested_sandbox() -> &'static str {
    match NESTED_SANDBOX.load(std::sync::atomic::Ordering::Relaxed) {
        1 => "available",
        2 => "denied",
        3 => "not_installed",
        _ => "unobserved",
    }
}
/// Dynamic host-capability sentence of `command_run` and `outside_command`.
fn nested_sandbox_note(tool: &str) -> Option<&'static str> {
    match (tool, nested_sandbox()) {
        ("command_run", "denied") => Some("Host fact: nested unprivileged sandbox startup (bubblewrap inside the command sandbox) is denied on this host. Do not run checks that start bubblewrap or another nested user namespace here (they fail with nested_sandbox_denied); the runtime refuses an explicit bubblewrap or unshare command, and the plan's runtime verification owns those checks. Report such a check as not run with this blocker."),
        ("outside_command", "denied") => Some("Host fact: nested unprivileged sandbox startup is denied on this host. A check that needs it belongs to runtime verification; use this route only for a host operation, not to retry a nested sandbox."),
        ("command_run", "available") => Some("Host fact: nested unprivileged sandbox startup works on this host."),
        _ => None,
    }
}
/// The owner-decision declaration of a model-authored owner question: the runtime
/// refuses an undeclared question and one about the process (`owner_gate` in
/// cortex-core), so the author decides process matters itself.
fn owner_decision_fields(schema: &mut Value) {
    let kind = json!({
        "type":"string","enum":["product_choice","spending","access","destructive_action","legal_safety","ambiguous_goal"],
        "description":"Required unless decision_kind is technical: why only the owner can decide. product_choice: a product or creative choice with real trade-offs; spending: money or paid scope beyond the task; access: credentials, accounts or access the runtime cannot obtain; destructive_action: a destructive or irreversible action outside the task; legal_safety: a legal or safety matter; ambiguous_goal: the goal itself is genuinely ambiguous. Process matters (review coverage, splitting work, retries, worktrees, uncommitted files, file counts, verification scope, engine or model choice, waiting for capacity) are never owner questions: decide them yourself; the runtime refuses such a question."
    });
    let why = json!({"type":"string","minLength":1,
        "description":"Required with owner_decision_kind: one sentence on why nobody but the owner can make this decision. Aim for 400 characters or fewer."});
    if let Some(properties) = schema["properties"].as_object_mut() {
        properties.insert("owner_decision_kind".to_owned(), kind.clone());
        properties.insert("why_only_owner".to_owned(), why.clone());
    }
    if let Some(items) = schema["properties"]["questions"]["items"]["properties"].as_object_mut() {
        items.insert("owner_decision_kind".to_owned(), kind);
        items.insert("why_only_owner".to_owned(), why);
    }
}
/// Unknown roles fail closed. Non-review stages share execution contracts.
pub fn catalogue(role: &str, profile: Option<&str>, stage: Option<&str>) -> Result<Vec<Value>> {
    let key = if role == "coordinator" {
        "coordinator||".to_owned()
    } else if role == "worker" {
        let profile = profile.ok_or(Error::Forbidden)?;
        format!(
            "worker|{}|{}",
            profile,
            if stage == Some("review") {
                "review"
            } else {
                "execution"
            }
        )
    } else {
        return Err(Error::Forbidden);
    };
    let ids = snapshot()["catalogues"][&key]
        .as_array()
        .ok_or(Error::Forbidden)?;
    let mut tools = ids
        .iter()
        .map(|id| snapshot()["tools"][id.as_str().unwrap()].clone())
        .collect::<Vec<_>>();
    if role == "coordinator" && stage.is_none() {
        for (name, title, description) in [
            (
                "start_review",
                "Start independent review",
                "Authorize independent review when the current runtime context reports review is ready. The runtime validates readiness on this turn and applies the review gates. End the turn on acceptance.",
            ),
            (
                "start_verification",
                "Start verification",
                "Authorize the current plan's verification when the runtime context reports verification is ready. The runtime validates readiness, required review and the checks already bound to this plan. End the turn on acceptance.",
            ),
        ] {
            tools.push(json!({
                "name": name,
                "title": title,
                "description": description,
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["request_key"],
                    "properties": {
                        "request_key": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 128,
                            "description": "Unique key for this decision. Reuse it only for an exact retry."
                        }
                    }
                }
            }));
        }
    }
    if let Some(discover) = tools.iter_mut().find(|t| t["name"] == "tools_discover") {
        discover["description"] = json!("List this channel's Cortex tools with {} and follow next_cursor. Pass a listed name for its full live schema. Cursors bind to this channel and catalogue. Deferred schemas are incomplete until retrieved through read_large_output.");
        discover["inputSchema"]["properties"]["name"]["description"] =
            json!("Exact bare name already listed on this channel, for example tools_discover. Omit name to list available tools. With name, omit cursor and limit.");
        discover["inputSchema"]["examples"] = json!([{}]);
    }
    if role == "worker" && tools.iter().any(|t| t["name"] == "project_read") {
        tools.push(json!({
            "name":"audit_predecessor_check",
            "title":"Compare a predecessor's check with current files",
            "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
            "description":"Inspect confirmed check references in a published execution report from this same task, including a failed earlier assignment, or compare one retained check's bound contents with your current checkout. Returns same, changed, or insufficient with the scope actually checked. This does not run or pass a check.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["report_id"],
                "properties":{
                    "report_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact published predecessor report ID. Earlier revisions of this same task qualify; reports of other tasks or projects do not."},
                    "tool_call_ref":{"type":"string","minLength":1,"maxLength":160,"description":"Exact retained check reference. Omit to list up to 24 reported references without reading current files."}
                }
            }
        }));
    }
    if tools.iter().any(|t| t["name"] == "read_report") {
        tools.push(json!({
            "name":"read_workspace_item",
            "title":"Read Workspace item metadata",
            "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
            "description":"Look up registered project, sprint or task metadata. Task entries include published report IDs. Read report content with read_report. Worker metadata lookups follow owner-linked scope.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "properties":{
                    "project_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact Workspace project ID. Required for a project lookup or continuation. If omitted for a sprint or task, search up to 16 registered projects and refuse ambiguous matches."},
                    "sprint_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact sprint ID; returns member task IDs. Do not combine with task_id."},
                    "task_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact Workspace task ID or runtime task ID; returns a task summary and report IDs. Do not combine with sprint_id."},

                    "cursor":{"type":"string","minLength":1,"maxLength":512,"description":"Exact next_cursor from the previous page. Pass the returned project_id and the same selector."},
                    "limit":{"type":"integer","minimum":1,"maximum":4000,"description":"Catalogue page size, capped at 20 entries (default 20)."}
                },
                "anyOf":[{"required":["project_id"]},{"required":["sprint_id"]},{"required":["task_id"]}]
            }
        }));
        if let Some(report) = tools.iter_mut().find(|t| t["name"] == "read_report") {
            report["inputSchema"]["properties"]["project_id"] = json!({"type":"string","minLength":1,"maxLength":128,"description":"Optional exact registered Workspace project ID for a published report lookup. Use it to disambiguate a report ID."});
            report["outputSchema"]["properties"]["task_id"] =
                json!({"type":"string","description":"Task that published this report."});
            report["outputSchema"]["properties"]["command_citations"] = json!({
                "type":"string",
                "description":"Guidance for command references or output IDs quoted on this page. Citations grant no access."
            });
            let desc = report["description"].as_str().unwrap_or_default();
            report["description"] = json!(format!("{desc} Read any published report by exact ID, including reports from another task or registered Workspace project. Follow next_cursor with this same tool."));
        }
    }
    if let Some(sources) = tools.iter_mut().find(|t| t["name"] == "list_sources") {
        sources["description"] = json!("List durable source references for the current task. Use after for source revisions, answered_after for the complete answered-question index, or constraint_after for the complete constraint index. The default source listing includes a bounded preview of answered questions.");
        let schema = &mut sources["inputSchema"];
        schema["properties"]["answered_after"] = json!({"type":"integer","minimum":0,"maximum":i64::MAX,
            "description":"List only answered owner questions, at most eight per page. Start with zero and follow next_answered_after until null. Each row has exact question_source_ref and source_ref for read_source. Use only one cursor."});
        schema["properties"]["constraint_after"] = json!({"type":"string","minLength":1,"maxLength":64,
            "description":"List only constraints, at most eight per page, including ones omitted from the recovery capsule. Start with the string 0 and follow next_constraint_after until null. Use each row's source_ref with read_source. Use only one cursor."});
        schema["not"] = json!({"anyOf":[{"required":["after","answered_after"]},{"required":["after","constraint_after"]},{"required":["answered_after","constraint_after"]}]});
    }
    if let Some(source) = tools.iter_mut().find(|t| t["name"] == "read_source") {
        source["description"] = json!("Read one source in the calling channel's current task, with provenance and a trust label. Stored images are returned whole as MCP image blocks. Other sources are byte pages. Decode chunk according to encoding (utf-8 or base64) and concatenate the bytes in offset order to reproduce sha256. Follow next_offset until null.");
        let mut refs = "Exact ref from list_sources, including <question_id>:question or <question_id>:answer for an answered question. For a constraint from this task's capsule, append :constraint to its ID. Numeric IDs name eligible task events. Use steering:<event_id>:constraint for an owner_steering ID.".to_owned();
        if role == "worker" && stage == Some("execution") {
            source["inputSchema"]["properties"]["offset"]["maximum"] =
                json!(9_007_199_254_740_991_u64);
            refs.push_str(" Your current assignment brief can supply exact source_ref values for its coordinator context, objective or competency rationale. Use each ref as given and follow next_offset until null.");
        }
        source["inputSchema"]["properties"]["source_ref"]["description"] = json!(refs);
    }
    if role == "worker" {
        for tool in &mut tools {
            let note = match tool["name"].as_str() {
                Some("scope_request") if stage != Some("review") => {
                    tool["description"] = json!("Use only when the assignment needs a different decomposition. Explain the missing prerequisite and name the paths it requires. Use access_request for additional work paths alone. Report failing tests, environment issues and incidental work in the result. With independent work running or ready, Cortex checkpoints this assignment and sends the prerequisite to the coordinator while siblings continue. Otherwise the task enters recovery for replanning. Neither route grants access. End the turn after acceptance.");
                    continue;
                }
                Some("scope_request") => {
                    tool["description"] = json!("Request a revised plan only when the scope makes this review impossible. Name the missing paths and explain the blocker. Independent work continues before replanning. The request grants no access and cannot replace review. End the turn after acceptance.");
                    continue;
                }
                Some("replan_request") => {
                    tool["description"] = json!("Request a revision of the remaining work when evidence shows that the current decomposition cannot reach the goal even with access_request. Report failing tests, environment issues and incidental work in the result. Independent work continues before replanning. End the turn after acceptance.");
                    continue;
                }
                Some("escalation_request") => {
                    tool["description"] = json!("Propose independent senior advice for one unresolved question that changes a concrete decision and cannot be answered from available evidence. Complexity, number of nodes and Deep mode do not trigger consultation. Independent work continues before replanning. The runtime schedules the validated consultation before the new plan executes. End the turn after acceptance.");
                    continue;
                }
                Some("access_request") => "A pending writer conflict can return shared_file_holders with eligible peer assignments and the requested paths they currently hold. The normal access wait still applies.",
                Some("project_read") => "The first direct text page may include shared_file_waiters or shared_file_proposal_ids for this exact file. Use shared_file_coordination to inspect proposals while you hold the write reservation.",
                _ => continue,
            };
            tool["description"] = json!(format!(
                "{} {note}",
                tool["description"].as_str().unwrap_or_default()
            ));
        }
        if stage == Some("execution") && tools.iter().any(|tool| tool["name"] == "access_request") {
            tools.push(json!({
                "name":"shared_file_coordination",
                "title":"Coordinate a shared-file change",
                "description":"Ask the exact peer from shared_file_holders about an interface or when to recheck, or propose an edit for a file assigned to a single writer in the current assignment. Use proposals to read pending edits and receipts during an active turn. The holder may take responsibility for an incoming proposal and then make and verify any agreed edit using its own write scope. These calls record coordination only. A receipt does not apply the proposed edit or change either worker's file access.",
                "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
                "inputSchema":{"type":"object","additionalProperties":false,"required":["action"],
                    "properties":{
                        "action":{"type":"string","enum":["ask","inbox","respond","propose_edit","proposals","take_responsibility"],"description":"Exchange a clarification about an open file wait, submit an edit proposal to the assigned writer, read proposals, or take responsibility for one."},
                        "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Stable idempotency key for ask, respond, propose_edit or take_responsibility."},
                        "path":{"type":"string","minLength":1,"maxLength":512,"description":"Exact project-relative file from your open access request (ask) or assigned shared-file proposal scope (propose_edit)."},
                        "peer_task_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact holder_task from shared_file_holders."},
                        "peer_assignment_ref":{"type":"string","minLength":1,"maxLength":256,"description":"Exact holder_assignment from shared_file_holders."},
                        "question":{"type":"string","enum":["interface_change","release_timing"],"description":"Ask whether the shared file interface will change or when to recheck the reservation."},
                        "exchange_id":{"type":"string","minLength":1,"maxLength":64,"description":"Exact incoming exchange_id from the inbox."},
                        "before_exchange_id":{"type":"string","minLength":1,"maxLength":64,"description":"Inbox only. Pass next_before_exchange_id from the previous page."},
                        "response":{"type":"string","enum":["unchanged","changing","still_working","ready_to_recheck","needs_coordinator"],"description":"For interface_change use unchanged, changing or needs_coordinator. For release_timing use still_working, ready_to_recheck or needs_coordinator. A response never releases the reservation."},
                        "edit":{"type":"string","minLength":1,"maxLength":4000,"description":"Concrete proposed change or small diff for the specified file, at most 4000 UTF-8 bytes. The holder reviews this text as part of its own assignment."},
                        "proposal_id":{"type":"string","minLength":1,"maxLength":64,"description":"Exact incoming ID from proposals. Only the bound current holder can take responsibility."},
                        "before_proposal_id":{"type":"string","minLength":1,"maxLength":64,"description":"Proposals only. Pass next_before_proposal_id from the previous page."}
                    },
                    "anyOf":[
                        {"required":["request_key","path","peer_task_id","peer_assignment_ref","question"],"additionalProperties":false,
                         "properties":{"action":{"enum":["ask"]},"request_key":{},"path":{},"peer_task_id":{},"peer_assignment_ref":{},"question":{}}},
                        {"additionalProperties":false,"properties":{"action":{"enum":["inbox"]},"before_exchange_id":{}}},
                        {"required":["request_key","exchange_id","response"],"additionalProperties":false,
                         "properties":{"action":{"enum":["respond"]},"request_key":{},"exchange_id":{},"response":{}}},
                        {"required":["request_key","path","edit"],"additionalProperties":false,
                         "properties":{"action":{"enum":["propose_edit"]},"request_key":{},"path":{},"edit":{}}},
                        {"additionalProperties":false,"properties":{"action":{"enum":["proposals"]},"before_proposal_id":{}}},
                        {"required":["request_key","proposal_id"],"additionalProperties":false,
                         "properties":{"action":{"enum":["take_responsibility"]},"request_key":{},"proposal_id":{}}}
                    ]
                }
            }));
        }
    }
    if role == "coordinator" && stage.is_none() {
        tools.push(json!({
            "name":"shared_file_coordination",
            "title":"Read pending shared-file proposals",
            "description":"Read proposals retained in this task when an original assignment attempt could not take responsibility for an edit. Consider the proposal with the current plan and file evidence. Arrange any remaining work through the existing planning and execution flow. Reading does not apply or approve an edit.",
            "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
            "inputSchema":{"type":"object","additionalProperties":false,"required":["action"],
                "properties":{
                    "action":{"type":"string","enum":["proposals"],"description":"Read pending proposals for the current task."},
                    "before_proposal_id":{"type":"string","minLength":1,"maxLength":64,"description":"Pass next_before_proposal_id from the previous page."}
                }
            }
        }));
    }
    use cortex_core::lifecycle::shared_conflict as conflict;
    let conflict_id = json!({"type":"string","minLength":1,"maxLength":128,"description":"Exact conflict_id from the current runtime brief."});
    let key = json!({"type":"string","minLength":1,"maxLength":128,"description":"Stable idempotency key for this exact submission."});
    if role == "coordinator" && stage == Some(conflict::STAGE) {
        tools.push(json!({
            "name":conflict::ASSIGN,
            "description":"Assign one resolver to the current preserved shared-file conflict. Original completed work and verification requirements remain bound. End the turn after acceptance.",
            "annotations":{"readOnlyHint":false,"idempotentHint":true},
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["request_key","conflict_id"],
                "properties":{"request_key":key,"conflict_id":conflict_id}}
        }));
    }
    if role == "worker" && stage == Some("execution") && profile == Some("worker-backend-dev") {
        tools.extend([
            json!({
                "name":conflict::READ,
                "description":"Read one verified version of an exact conflicted file. Only the assigned resolver can use this tool. Follow next_offset to the end of each version.",
                "annotations":{"readOnlyHint":true,"idempotentHint":true},
                "inputSchema":{"type":"object","additionalProperties":false,
                    "required":["conflict_id","path","side"],
                    "properties":{
                        "conflict_id":conflict_id,
                        "path":{"type":"string","minLength":1,"maxLength":512,"description":"Exact path from this conflict's runtime brief."},
                        "side":{"type":"string","enum":["base","target","source"],"description":"Common base, current canonical version, or incoming worker version."},
                        "offset":{"type":"integer","minimum":0,"maximum":conflict::FILE_BYTES,"description":"Unicode scalar offset. Start at zero and pass next_offset from the preceding response."},
                        "byte_limit":{"type":"integer","minimum":4,"maximum":conflict::PAGE_BYTES,
                            "description":"Maximum UTF-8 bytes in this page, default 6000. Use a larger page for a large file when the caller can consume it."}
                    }}
            }),
            json!({
                "name":conflict::SUBMIT,
                "description":"Submit exact UTF-8 resolutions for the conflicted paths. Use files for up to 192000 combined bytes, or append pages and then seal for larger files. The runtime applies only a complete submission after the resolver's result and confirmed exit.",
                "annotations":{"readOnlyHint":false,"idempotentHint":true},
                "inputSchema":{"type":"object","additionalProperties":false,
                    "required":["request_key","conflict_id"],
                    "anyOf":[{"required":["files"]},{"required":["page"]},{"required":["seal"]},{"required":["reset_path"]}],
                    "not":{"anyOf":[{"required":["files","page"]},{"required":["files","seal"]},{"required":["page","seal"]},
                        {"required":["files","reset_path"]},{"required":["page","reset_path"]},{"required":["seal","reset_path"]}]},
                    "properties":{
                        "request_key":key,
                        "conflict_id":conflict_id,
                        "files":{"type":"array","minItems":1,"maxItems":64,"items":{"type":"object",
                            "additionalProperties":false,"required":["path","text"],"properties":{
                                "path":{"type":"string","minLength":1,"maxLength":512,"description":"One exact conflicted path."},
                                "text":{"type":"string","maxLength":2 * conflict::PAGE_BYTES,"description":"Full resolved file contents, including final newline when required."}
                            }}},
                        "page":{"type":"object","additionalProperties":false,"required":["path","offset","text","complete"],"properties":{
                            "path":{"type":"string","minLength":1,"maxLength":512,"description":"One exact conflicted path."},
                            "offset":{"type":"integer","minimum":0,"maximum":conflict::FILE_BYTES,
                                "description":"UTF-8 byte offset in the resolved file. Begin at zero and pass next_offset from the preceding submission for this path."},
                            "text":{"type":"string","maxLength":conflict::PAGE_BYTES,
                                "description":"Next contiguous UTF-8 text, at most 96000 bytes per page and 4 MiB per file."},
                            "complete":{"type":"boolean","description":"Set true only when this page finishes the file."}
                        }},
                        "seal":{"type":"boolean","enum":[true],"description":"Accept the complete assembled pages for all exact conflicted paths."},
                        "reset_path":{"type":"string","minLength":1,"maxLength":512,"description":"Clear the unsealed pages for this exact path. To upload again from zero, use fresh page request keys."}
                    }}
            })
        ]);
    }
    use cortex_core::lifecycle::waits::dependency;
    if role == "worker" && stage == Some("execution") {
        tools.push(json!({
            "name":cortex_core::workspace::worktrees::assignments::READ_DEPENDENCY_FILE,
            "description":"Read a canonical producer file from your exact isolated dependency continuation. Returns text only when its current bytes match the producer's recorded file digest. This does not modify your checkout or authorize writes. For files without a recorded digest or unsupported contents, use the producer report and record any missing evidence.",
            "annotations":{"readOnlyHint":true,"idempotentHint":true,"openWorldHint":false},
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["wait_id","path"],"properties":{
                    "wait_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact wait_id from your dependency continuation."},
                    "path":{"type":"string","minLength":1,"maxLength":512,"description":"Exact project-relative producer file path."},
                    "offset":{"type":"integer","minimum":0,"maximum":1048576,"description":"Zero-based byte offset. Start at zero and pass next_offset from the prior result to get the next text segment."}
                }}
        }));
        tools.push(json!({
            "name":dependency::REQUEST,
            "description":"Signal a dependency as soon as this execution node needs another step's result. Retain the completed work, exact blocker and verification criteria. Continue independent work. If the dependency blocks all remaining work, explicitly checkpoint the node to release its worker slot.",
            "annotations":{"readOnlyHint":false,"idempotentHint":true},
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["request_key","completed_work","needed_result","blocker_evidence","verification","next_action"],
                "properties":{
                    "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Stable key for this exact checkpoint."},
                    "completed_work":{"type":"string","minLength":1,"description":"Completed work to preserve, with exact paths or report references as applicable. Aim for 1000 characters or fewer."},
                    "needed_result":{"type":"string","minLength":1,"description":"Specific result another execution step must deliver. Aim for 1000 characters or fewer."},
                    "blocker_evidence":{"type":"string","minLength":1,"description":"Observed evidence that the node cannot proceed without this result. Aim for 1000 characters or fewer."},
                    "verification":{"type":"string","minLength":1,"description":"What can verify that the result satisfies the dependency. Aim for 1000 characters or fewer."},
                    "next_action":{"type":"string","minLength":1,"description":"Exact next action after the needed result arrives. Aim for 1000 characters or fewer."}
                }}
        }));
    }
    if role == "worker" && stage == Some("execution") {
        tools.push(json!({
            "name":dependency::CHECKPOINT,
            "description":"Checkpoint this exact dependency after doing all work possible with current inputs. Record the latest completed work and next action. The runtime verifies earlier command outcomes and releases the slot after observed process settlement. End the turn after acceptance.",
            "annotations":{"readOnlyHint":false,"idempotentHint":true},
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["request_key","wait_id","completed_work","next_action"],
                "properties":{
                    "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Stable key for this exact checkpoint."},
                    "wait_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact dependency wait id returned to this worker."},
                    "completed_work":{"type":"string","minLength":1,"description":"Latest completed work to preserve, with paths or report references as applicable. Aim for 1000 characters or fewer."},
                    "next_action":{"type":"string","minLength":1,"description":"Exact action that resumes the blocked work. Aim for 1000 characters or fewer."}
                }}
        }));
    }
    if role == "coordinator" && stage == Some(dependency::STAGE) {
        let steering = catalogue(role, profile, Some("active_steering"))?;
        let amendment = steering
            .iter()
            .find(|t| t["name"] == "steer_plan")
            .ok_or(Error::Forbidden)?;
        let new_step = &amendment["inputSchema"]["properties"]["changes"]["properties"]
            ["upsert_tasks"]["items"];
        tools.retain(|t| active_steering_read(t["name"].as_str().unwrap_or_default()));
        tools.push(json!({
            "name":dependency::RESOLVE,
            "description":"Resolve the handed checkpoint by reusing a matching completed execution step, linking a current step, or proposing exactly one new execution step through the active-plan validator. Check completed evidence with the advertised report tools before linking it. Keep prior scope and owner constraints. End the turn after acceptance.",
            "annotations":{"readOnlyHint":false,"idempotentHint":true},
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["request_key","wait_id","expected_plan","producer"],
                "properties":{
                    "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Stable key for this exact decision."},
                    "wait_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact checkpoint handed to this channel."},
                    "expected_plan":{"type":"string","minLength":64,"maxLength":64,"description":"Plan digest from this turn's runtime snapshot."},
                    "producer":{"type":"string","minLength":1,"maxLength":128,"description":"Exact execution step delivering the requested result."},
                    "new_step":new_step
                }}
        }));
    }
    if role == "coordinator" || (role == "worker" && stage == Some("execution")) {
        tools.extend(workspace_task_proposals());
    }
    if role == "coordinator" {
        tools.push(json!({"name":"peer_coordination","title":"Coordinate with a peer task",
            "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
            "description":"Coordinate only with other tasks in this project. Use action=discover without target_task_id to list peers when you do not have a peer ID. Use action=context only with target_task_id set to one exact discovered or authenticated peer ID, never your own task ID. context is not discovery or a way to read your own task. Then send a bounded message, read your inbox, or reply. For a live checkout conflict, yield_offer asks the holding coordinator to yield at a safe checkpoint. The holder can accept or decline that exact offer, and the requester can withdraw it before transfer. An active steering coordinator can register or cancel its own task's wait for a peer when the exact handed owner instruction asks for it. The receiver sees the authenticated source task and attempt, never an owner message. This never changes another task's plan or permissions.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["action"],"properties":{
                "action":{"type":"string","enum":["discover","context","send","inbox","reply","yield_offer","yield_accept","yield_decline","yield_withdraw","wait_for_task","cancel_task_wait"],"description":"discover lists other tasks and their exact IDs; it needs no target_task_id. context reads one other task and requires target_task_id from discovery or an authenticated peer message. It does not read your own task's context. inbox reads your task's received peer messages. send, yield_offer and wait_for_task also require the exact other task's target_task_id."},"request_key":{"type":"string","minLength":1,"maxLength":128},
                "target_task_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact ID of another task in this project, never your own task ID. Required for context, send, yield_offer and wait_for_task. Use action=discover first when you do not have a peer ID; do not guess an ID or use context without one."},"sprint_id":{"type":"string","minLength":1,"maxLength":128},"cursor":{"type":"string","minLength":1,"maxLength":64},
                "source_request":{"type":"string","minLength":1,"maxLength":128,"description":"Exact owner instruction handed to this active steering channel."},"until":{"type":"string","enum":["completed","terminal"],"description":"Completed requires the COMPLETED task state. Terminal also accepts FAILED or CANCELLED."},"wait_id":{"type":"integer","minimum":1},
                "offer_id":{"type":"integer","minimum":1,"description":"Exact runtime checkout-yield offer ID received through peer coordination."},"message_id":{"type":"string","minLength":1,"maxLength":128},"kind":{"type":"string","enum":["inform","ask"]},"body":{"type":"string","minLength":1,"maxLength":16000,"description":"Message text. The UTF-8 length after JSON escaping is limited to 16000 bytes."},"limit":{"type":"integer","minimum":1,"maximum":50}},
                "anyOf":[
                    {"properties":{"action":{"enum":["discover","inbox"]}}},
                    {"required":["target_task_id"],"properties":{"action":{"enum":["context"]}}},
                    {"required":["request_key","target_task_id","body"],"properties":{"action":{"enum":["send"]}}},
                    {"required":["request_key","message_id","body"],"properties":{"action":{"enum":["reply"]}}},
                    {"required":["request_key","target_task_id"],"additionalProperties":false,"properties":{"action":{"enum":["yield_offer"]},"request_key":{},"target_task_id":{}}},
                    {"required":["request_key","source_request","target_task_id","until"],"additionalProperties":false,"properties":{"action":{"enum":["wait_for_task"]},"request_key":{},"source_request":{},"target_task_id":{},"until":{}}},
                    {"required":["request_key","source_request","wait_id"],"additionalProperties":false,"properties":{"action":{"enum":["cancel_task_wait"]},"request_key":{},"source_request":{},"wait_id":{}}},
                    {"required":["request_key","offer_id"],"additionalProperties":false,"properties":{"action":{"enum":["yield_accept","yield_decline","yield_withdraw"]},"request_key":{},"offer_id":{}}}
                ],
                "allOf":[{"if":{"properties":{"action":{"const":"context"}}},"then":{"required":["target_task_id"]}},{"if":{"properties":{"action":{"const":"send"}}},"then":{"required":["request_key","target_task_id","body"]}},{"if":{"properties":{"action":{"const":"reply"}}},"then":{"required":["request_key","message_id","body"]}},{"if":{"properties":{"action":{"const":"yield_offer"}}},"then":{"required":["request_key","target_task_id"]}},{"if":{"properties":{"action":{"enum":["yield_accept","yield_decline","yield_withdraw"]}}},"then":{"required":["request_key","offer_id"]}}]}}));
    }
    if role == "coordinator" && stage == Some("handoff") {
        // A failed specialist can hand one blocked node to another qualified
        // role without cancelling independent branches. The runtime validates
        // the node, previous assignment, scope and idempotency key.
        tools.push(json!({
            "name":"handoff_retry",
            "title":"Resolve one scoped worker handoff",
            "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
            "description":"Resolve exactly one failed execution node after a role handoff, access failure or network outage. For an outage choose a changed authorized method that avoids the unavailable endpoint, or explain why no such method can meet the goal in wait_reason. Never bypass a provider hold. For access failures, diagnose whether another currently authorized method can deliver the goal; a refused method alone does not establish that the owner must act. An access retry must state its changed authorized approach in objective; an unchanged objective is refused. Retry it at the current revision when the blocked work fits its existing authority. Check that the previous process and receipts have settled. If a necessary repair instead needs writes outside its scope or the node is read-only, record the reason and paths for ordinary coordinator recovery. This records the need for a revised plan without authorizing the writes. For access or outage diagnosis, replan_reason may also record a necessary different approach within the existing scope. If actual access is indispensable and no authorized alternative meets the goal, use owner_action_reason instead of role or replan_reason. That opens the existing access action without granting access. Independent nodes remain untouched by the handoff.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["request_key","node","previous_assignment","objective","scope"],
                "oneOf":[
                    {"required":["role"]},
                    {"required":["replan_reason"]},
                    {"required":["owner_action_reason"]},
                    {"required":["wait_reason"]}
                ],
                "properties":{
                    "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Stable key for this exact handoff proposal. Reuse only to replay the same call."},
                    "node":{"type":"string","minLength":1,"maxLength":128,"description":"Exact failed node id from the recovery capsule."},
                    "previous_assignment":{"type":"string","minLength":1,"maxLength":256,"description":"Exact failed assignment reference for that node."},
                    "role":{"type":"string","enum":["explorer","general"],"description":"Required for an in-scope retry. Choose the qualified execution base. Omit when recording a reason instead."},
                    "objective":{"type":"string","minLength":1,"description":"Concrete blocked work for the replacement, preserving the original goal. After an access failure or outage, explain the changed authorized approach; an unchanged objective is refused. Aim for 4000 characters or fewer."},
                    "scope":{"type":"array","minItems":1,"maxItems":128,"description":"For a retry, a subset of the existing scope. With replan_reason, the project-relative paths that need writes.","items":{"type":"string","minLength":1,"maxLength":512}},
                    "replan_reason":{"type":"string","minLength":1,"description":"Set when essential writes require a revised plan because they fall outside scope or the node is read-only, or an access or outage diagnosis requires a different plan. Explain the confirmed blocker and changed approach. Omit role and owner_action_reason. Aim for 1000 characters or fewer."},
                    "wait_reason":{"type":"string","minLength":1,"description":"Only for a runtime-classified external outage. Explain why the unavailable endpoint is indispensable and no authorized alternative meets the original goal. Omit role and other reasons. The runtime schedules a recheck of the recorded endpoint. Aim for 1000 characters or fewer."},
                    "owner_action_reason":{"type":"string","minLength":1,"description":"Only for a runtime-classified access diagnosis. Explain why the failed operation is indispensable to the original goal and why currently authorized alternatives cannot achieve it. Omit role and replan_reason. This retains the exact failure and opens the existing access wait; it grants no permission. Aim for 1000 characters or fewer."}
                }
            }
        }));
    }
    if role == "coordinator" {
        tools.push(json!({
            "name":"release_verification_set",
            "title":"Choose the release verification level",
            "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":false,"openWorldHint":false},
            "description":"During planning, choose the release-verification level this task needs once, before submitting the plan. Call it when the work changes the Cortex desktop package: dev for a Dev-channel package check, release for a release-channel package check. Skip it for ordinary work, which needs none. The first choice is final: the runtime refuses a second one and you cannot change a level that is already set. If you cannot tell which level fits, ask the owner with user_question_request, in plain language with selectable options, and then call this tool with the answer.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["channel","reason"],
                "properties":{
                    "channel":{"type":"string","enum":["dev","release"],"description":"dev: verify the Dev-channel desktop package. release: verify the release-channel desktop package."},
                    "reason":{"type":"string","minLength":1,"description":"One or two English sentences saying which task content decides this level. Aim for 1000 characters or fewer."}
                }
            }
        }));
    }
    if role == "coordinator" {
        tools.push(json!({
            "name":"coordinator_route_request",
            "title":"Request a stronger coordinator route",
            "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
            "description":"Ask the runtime to run this task's coordinator on a more capable route from your next turn on: a higher effort, another model, or a higher tier. Use it when the work proves clearly harder than it first looked: much wider than described, contradictory worker results, an architectural problem, or plan refusals you cannot resolve at this level. You only request; the runtime decides against the owner's policy, the task's escalation setting, allowed tiers and efforts, provider limits and cost, and answers at once with accepted or refused and a code. A route never changes in the middle of a turn: after an accepted answer, record your progress in the task and end the turn, and the next turn starts on the new route from the retained task state. A task whose coordinator the owner chose explicitly is never changed.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["request_key","target","reason"],
                "properties":{
                    "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Stable key for this request. Reuse it only to replay the same call."},
                    "target":{"type":"string","enum":["effort","model","tier"],"description":"effort: the same model at a higher effort. model: a different, more capable model. tier: the tier named by target_tier."},
                    "target_tier":{"type":"string","enum":["standard","deep","flagship"],"description":"Required with target tier and omitted otherwise. flagship is the Frontier tier."},
                    "reason":{"type":"string","minLength":1,"description":"One or two English sentences saying what you learned that the first assessment did not know. Aim for 1000 characters or fewer."},
                    "evidence":{"type":"array","minItems":1,"maxItems":8,"description":"Exact published report ids or worker result references that show why. Required for the flagship tier and for a repeated model or tier request.",
                        "items":{"type":"string","minLength":1,"maxLength":256}}
                },
                "allOf":[{"if":{"properties":{"target":{"const":"tier"}}},"then":{"required":["target_tier"]}}]
            }
        }));
    }
    if role == "coordinator" && stage == Some("handoff") {
        tools.retain(|t| {
            t["name"] == "handoff_retry"
                || active_steering_read(t["name"].as_str().unwrap_or_default())
        });
    }
    if let Some(context) = tools.iter_mut().find(|t| t["name"] == "task_get_context") {
        context["inputSchema"]["properties"]["include_plan"] = json!({
                "type":"boolean",
                "description":"Set true for the exact current plan alone, with state, revision, digest and locked_nodes. Use this when current_nodes previews are clipped. Read deferred data with read_large_output. A null plan means none was accepted yet. Omit for the capsule with node statuses, report references and pending_phase when the current plan is ready for independent review or verification."
        });
    }
    if role == "coordinator" {
        if let Some(check) = tools
            .iter_mut()
            .find(|t| t["name"] == "verification_submit")
        {
            let description =
                &mut check["inputSchema"]["properties"]["verification"]["description"];
            *description = json!(description.as_str().unwrap_or_default().replace(
                "submit a new plan instead",
                "link a repair to the affected step in the current plan"
            ));
        }
        if let Some(replan) = tools.iter_mut().find(|t| t["name"] == "replan_request") {
            replan["description"] = json!("Request a planning turn to revise remaining work in the same plan when the current decomposition cannot reach the goal. State the reason and the evidence that changed. After verification passes, replan for a check only if the owner requested it or the unchecked change puts the requested result at real risk. Otherwise disclose retained not_run or unverified checks in synthesis_submit.not_verified with their blockers once all outcomes are met. Preserve applicable completed work. End the turn on acceptance. In PLANNING use plan_submit directly.");
        }
    }
    if let Some(plan) = tools.iter_mut().find(|t| t["name"] == "plan_submit") {
        let description = plan["description"].as_str().unwrap_or_default();
        plan["description"] = json!(format!("{description} Continue one plan throughout the task, including after review and recovery. Read current_nodes and their reports before revising remaining work. Only never-claimed pending steps can be edited in place. Stop running work explicitly when necessary and await settlement. Submit every remaining step, including unchanged pending work. Omitted pending steps are cancelled. Preserve applicable completed steps. The receipt lists retained_execution ids when the runtime reuses exact results. Answer plans, typed sprint outputs, private handoff checks and outcome actions require current assignments. For a repair, identify the affected step, finding and changed input in the objective. A changed assignment under the same id is a successor, not a rewrite of the earlier result. The coordinator owns the work strategy, task ordering and the decision to request an intermediate review. Choose Fast, Collaborative or Deep from the task evidence, assign independent work explicitly, and keep an intermediate review only when it protects a concrete integration risk. The runtime validates permissions, dependencies, resource limits, review requirements and completion evidence; it does not invent a decomposition or replace a coordinator decision. On plan_inputs_changed, send each read_batches entry to read_batch, reassess the changed inputs and revise the plan before resubmitting."));
        let verification =
            &mut plan["inputSchema"]["properties"]["plan"]["properties"]["verification"];
        verification["title"] =
            json!("[] for answer or read-only sprint planning, otherwise 1..16 checks");
        verification["description"] = json!("Always send this field. Send [] for deliverable=answer or read-only sprint planning. Otherwise supply 1 to 16 checks, even with no file changes. Use documented commands with confirmed coverage, including the full suite when required or when diagnosis cannot bound the impact. Preserve applicable required checks. The runtime appends omitted outstanding commands from task_get_context plan_summary.required_verification. It checks command availability before accepting the plan and runs accepted checks after review. If a tool is missing, arrange project-private installation or another executable approach before asking the owner. Direct output-generating checks to writable invocation scratch (TMPDIR) or use a documented isolated check.");
        verification["items"]["description"] = json!("One check as literal argv. Its exit status must assert the expected result, for example [\"test\",\"-f\",\"notes/a.txt\"] or [\"grep\",\"-q\",\"alpha\",\"notes/a.txt\"]. wc, ls, cat, read-only Git and nonquiet search output are observations for the report. Use separate argv entries for separate checks, including checks originally joined with &&, ;, a pipe or a newline.");
        verification["items"]["items"]["description"] = json!("One literal argument. Include the documented interpreter if needed. No shell operator tokens, backticks or command substitution. Use env NAME=value for variables. Where expansion or shell setup is needed, pass one check in an explicit script argument, for example [\"sh\",\"-ec\",\"tsc --outDir \\\"$TMPDIR/dist\\\"\"]; runtime argv has no expansion.");
        let properties = &mut plan["inputSchema"]["properties"]["plan"]["properties"];
        let carried = &mut properties["carried_outcomes"]["description"];
        *carried = json!("List outcomes already delivered and approved by copying exact id and report_ref pairs from task_get_context plan_summary.carry_forward_available or the plan_outcome_uncovered reply. Keep each id in outcomes, omit it from all task delivers, and omit deferred for that outcome (plan_carry_forward_conflict). Review and verification still cover carried outcomes.");
        let outcomes = &mut properties["outcomes"]["description"];
        *outcomes = json!(outcomes.as_str().unwrap_or_default().replace(
            "Each outcome is delivered by at least one task (its delivers lists the id) or carries deferred with its reason (plan_outcome_uncovered, plan_outcome_deferral_conflict).",
            "Each outcome is delivered by at least one task (its delivers lists the id), carried via carried_outcomes, or deferred with a reason.",
        ));
        properties["tasks"]["items"]["properties"]["competencies"]["title"] =
            json!("Technical writing uses documentation");
        properties["tasks"]["items"]["properties"]["base_sufficiency_reason"]["title"] =
            json!("required for competencies=[]");
        let dependencies =
            &mut properties["tasks"]["items"]["properties"]["dependencies"]["description"];
        let original = dependencies.as_str().unwrap_or_default();
        *dependencies = json!(format!("{original} When continuing the same plan, you may reference an omitted completed predecessor by its exact id if the runtime can retain its bound result. Inspect the report before relying on it."));
        properties["tasks"]["items"]["properties"]["required_tools"] = json!({
            "type":"array","minItems":1,"maxItems":16,"uniqueItems":true,
            "items":{"type":"string","pattern":"^[a-z0-9_]+$","minLength":1,"maxLength":64},
            "description":"List the exact Cortex tool names this execution worker must call, for example project_edit. Omit when no particular tool is essential. The coordinator chooses the worker and its assignment from this requirement. Runtime checks that the selected route advertises the tool and access, then enforces the boundary. Explorer and read_only workers cannot write. Give workers the input data from coordinator-only reads via context or required_reports. Keep service-owned operations outside worker assignments. This declaration grants no permissions."
        });
        let statement =
            &mut properties["outcomes"]["items"]["properties"]["statement"]["description"];
        let original = statement.as_str().unwrap_or_default();
        *statement = json!(format!("{original} Independent review happens before runtime verification. Describe the deliverable the reviewer can inspect at that point. Put its acceptance command in verification. Never require the result of that pending command as evidence for approving the same revision. Keep any requested measurements and comparisons owed until actual results are available."));
        let after =
            &mut properties["outcomes"]["items"]["properties"]["after_verification"]["description"];
        let original = after.as_str().unwrap_or_default();
        *after = json!(format!("{original} A successful verification and reporting its result in the final answer are part of normal completion. Bind a checkable deliverable to its implementation and verification. Reserve a separate post-verification phase for work that still has to happen after the check passes. After a failed check, retain every existing after_verification flag and its deferral until verification succeeds (plan_outcome_verification_pending). Use the failure evidence to plan the next change without repeating completed measurements."));
        properties["verification_outcomes_by_command"] = json!({
            "type":"array","maxItems":16,
            "description":"Declare outcome-specific checks. Each entry repeats one exact verification argv and lists all outcomes that check serves. Omit general checks and commands with unknown applicability. On replan, omit inherited entries to retain their original bindings. Do not bind a retained command to different outcomes. A check can be excluded later only if the owner confirms the removal of all its bound outcomes.",
            "items":{"type":"object","additionalProperties":false,"required":["argv","outcomes"],
                "properties":{
                    "argv":properties["verification"]["items"].clone(),
                    "outcomes":{"type":"array","minItems":1,"maxItems":32,"uniqueItems":true,
                        "items":{"type":"string","minLength":1,"maxLength":64}}
                }}
        });
        plan["inputSchema"]["properties"]["plan"]["properties"]["private_handoff_review"] = json!({
            "type":"object","additionalProperties":false,"required":["audio","transcript"],
            "description":"For a private handoff only, register the word-for-word comparison of this recording and transcript. This does not exclude the check or authorize publication. When the review cannot run the check, the runtime can ask the owner whether to continue this private handoff without it.",
            "properties":{
                "audio":{"type":"string","minLength":1,"maxLength":512,"description":"Exact project-relative recording file path."},
                "transcript":{"type":"string","minLength":1,"maxLength":512,"description":"Exact project-relative transcript file path, different from audio."}
            }
        });
    }
    if role == "coordinator"
        && !matches!(
            stage,
            Some("owner_decision" | "active_steering" | "handoff")
        )
    {
        if let Some(question) = tools
            .iter_mut()
            .find(|t| t["name"] == "user_question_request")
        {
            let schema = &mut question["inputSchema"];
            schema["properties"]["scope_reduction"] = json!({
                "type":"object","additionalProperties":false,"required":["source_request","exclude_outcomes"],
                "description":"Cite the latest owner steering request for the current plan and identify the existing outcomes it excludes. Send only this field and request_key. The runtime confirms a reduction directly only when the instruction unambiguously removes every named outcome. Removing a check alone does not exclude its outcome. Otherwise the owner selects the exact outcomes and exclusively bound checks before planning resumes. A proposal alone changes no scope.",
                "properties":{
                    "source_request":{"type":"string","minLength":1,"maxLength":128},
                    "exclude_outcomes":{"type":"array","minItems":1,"maxItems":31,"uniqueItems":true,
                        "items":{"type":"string","minLength":1,"maxLength":64}}
                }
            });
            let kind = json!({
                "type":"string","enum":["technical"],
                "description":"Optional. Use technical, with a recommended option, whenever the choice is purely technical or process and you can name the safe default (for example whether to run a full test suite, retry, keep both versions of a conflicting file, re-route work or pick between equivalent implementations): the runtime applies your recommendation without asking the owner, records the decision and its reason as an event the owner sees, and returns it to you; only the other questions of a batch are asked, together. This is the default for technical choices, because every owner question costs the owner waiting time. Omit it only for product or scope decisions, and never set it for credentials, deletion, sudo, paid or production actions, Cortex private state or any owner consent: such a question is always asked."
            });
            schema["properties"]["decision_kind"] = kind.clone();
            if let Some(items) =
                schema["properties"]["questions"]["items"]["properties"].as_object_mut()
            {
                items.insert("decision_kind".to_owned(), kind);
            }
            owner_decision_fields(schema);
            let normal = json!({"if":schema["if"],"then":schema["then"],"else":schema["else"]});
            for key in ["if", "then", "else"] {
                schema.as_object_mut().unwrap().remove(key);
            }
            schema["if"] = json!({"required":["scope_reduction"]});
            schema["then"] = json!({"not":{"anyOf":[
                {"required":["question"]},{"required":["options"]},{"required":["description"]},
                {"required":["recommended"]},{"required":["questions"]},
                {"required":["skill_proposal"]},{"required":["owner_action"]}
            ]}});
            schema["else"] = normal;
        }
    }
    if role == "worker" {
        if let Some(question) = tools.iter_mut().find(|t| t["name"] == "ask_question") {
            let kind = json!({
                "type":"string","enum":["technical"],
                "description":"Set technical for an unresolved technical choice that needs the coordinator. Include your recommendation. The coordinator can answer within existing authority or explicitly forward a decision only the owner can make. Omit this marker for product or scope choices, credentials, deletion, sudo, paid or production actions, Cortex private state and owner consent."
            });
            let schema = &mut question["inputSchema"];
            schema["properties"]["decision_kind"] = kind.clone();
            if let Some(items) =
                schema["properties"]["questions"]["items"]["properties"].as_object_mut()
            {
                items.insert("decision_kind".to_owned(), kind);
            }
            owner_decision_fields(schema);
        }
    }
    if stage == Some("review") {
        if let Some(result) = tools.iter_mut().find(|t| t["name"] == "result_submit") {
            if let Some(coverage) = result["inputSchema"]["properties"].get_mut("not_covered") {
                coverage["items"]["properties"]["check_id"] = json!({
                    "type":"string","enum":["private_handoff_transcript"],
                    "description":"Only when the review packet advertises this check and the word-for-word comparison could not run. Use the same ID as item, with tool_unavailable as blocker. Report unread files separately."
                });
            }
            result["inputSchema"]["properties"]["replacement_decisions"] = json!({
                "type":"array",
                "description":"Independent reviewer decisions for pending corrected-check proposals. Use each tuple from the review packet once. Approve only when the evidence supports every proposed replacement.",
                "items":{
                    "type":"object", "additionalProperties":false,
                    "required":["criterion","failed_receipt","corrected_receipt","decision","reason"],
                    "properties":{
                        "criterion":{"type":"string","minLength":1,"maxLength":128},
                        "failed_receipt":{"type":"string","minLength":1,"maxLength":128},
                        "corrected_receipt":{"type":"string","minLength":1,"maxLength":128},
                        "decision":{"type":"string","enum":["accept","reject"]},
                        "reason":{"type":"string","minLength":1,"description":"Aim for 1000 characters or fewer."}
                    }
                }
            });
        }
    }
    if role == "coordinator" && stage != Some("active_steering") {
        if let Some(peer) = tools.iter_mut().find(|t| t["name"] == "peer_coordination") {
            if let Some(actions) =
                peer["inputSchema"]["properties"]["action"]["enum"].as_array_mut()
            {
                actions.retain(|action| {
                    !matches!(action.as_str(), Some("wait_for_task" | "cancel_task_wait"))
                });
            }
        }
    }
    if role == "coordinator" && stage == Some("peer_coordination") {
        tools.retain(|t| {
            matches!(
                t["name"].as_str(),
                Some("peer_coordination" | "tools_discover")
            )
        });
    }
    if role == "coordinator" {
        if let Some(plan_tool) = tools.iter_mut().find(|t| t["name"] == "plan_submit") {
            plan_tool["inputSchema"]["properties"]["plan"]["properties"]["outcomes"]["items"]
                ["properties"]["ready_action"] = json!({
                "type":"object","additionalProperties":false,"required":["repository","issue"],
                "description":"Requires review_policy.intermediate=true. Close one exact GitHub issue when its single repair node, independent scoped review and every verification command bound to this outcome have current evidence. Only use for an owner-requested early close. Use one repair node whose delivers contains this outcome. The repository must match the checkout's GitHub origin. This declaration grants no authorization.",
                "properties":{
                    "repository":{"type":"string","maxLength":140,"pattern":"^[A-Za-z0-9][A-Za-z0-9-]{0,38}/[A-Za-z0-9._-]{1,100}$","description":"Exact GitHub owner/repository for this issue."},
                    "issue":{"type":"integer","minimum":1,"maximum":2147483647,"description":"Exact GitHub issue number."}
                }
            });
        }
    }
    if role == "coordinator" && stage == Some("active_steering") {
        let mut plan = tools
            .iter()
            .find(|t| t["name"] == "plan_submit")
            .and_then(|t| t["inputSchema"]["properties"].get("plan"))
            .cloned()
            .ok_or(Error::Forbidden)?;
        tools.retain(|t| {
            t["name"] == "peer_coordination"
                || active_steering_read(t["name"].as_str().unwrap_or_default())
        });
        let source = json!({"type":"string","minLength":1,"maxLength":128,
            "description":"Exact owner message request shown in this steering prompt."});
        let key = json!({"type":"string","minLength":1,"maxLength":128,
            "description":"Stable action key; reuse only for an exact retry of this owner message's action."});
        plan["description"] = json!("Full editable plan from the steering snapshot. Add fresh task ids, revise pending tasks and their dependencies, or omit pending tasks to cancel them. Keep every locked task, verification command and existing verification_requires_outcomes declaration identical, and carry all accepted outcomes. A legacy plan without that declaration may add it. Remove or replace dependencies on cancelled tasks. For a new task set model to auto and omit other routing fields. For an existing task retain its exact routing fields.");
        let node = &mut plan["properties"]["tasks"]["items"];
        node.as_object_mut()
            .ok_or(Error::Forbidden)?
            .remove("anyOf");
        node["required"]
            .as_array_mut()
            .ok_or(Error::Forbidden)?
            .retain(|field| field != "competencies");
        node["properties"]["competencies"]["description"] = json!("New or edited nodes must explicitly select competencies and explain an empty selection. Retain an untouched node's existing selection and rationale verbatim, including absence from a legacy snapshot.");
        let role = &mut node["properties"]["role"];
        *role = json!({"type":"string","minLength":1,"maxLength":80,
            "description":"Use explorer or general for new nodes or role changes. An existing node may keep its exact role from the steering snapshot."});
        // A targeted upsert never carries routing: the runtime keeps an existing
        // node's routing and gives fresh nodes automatic routing, and refuses any
        // explicit routing field (`active_plan_routing_locked`). Close the item
        // schema so the advertised shape matches what the runtime accepts.
        let mut upsert_node = node.clone();
        {
            let forbidden = [
                "complexity",
                "work_kind",
                "provider",
                "model",
                "model_reason",
            ];
            upsert_node["required"]
                .as_array_mut()
                .ok_or(Error::Forbidden)?
                .retain(|field| !forbidden.iter().any(|name| field == name));
            let properties = upsert_node["properties"]
                .as_object_mut()
                .ok_or(Error::Forbidden)?;
            for name in forbidden {
                properties.remove(name);
            }
            upsert_node["additionalProperties"] = json!(false);
        }
        plan["properties"]["outcomes"]["description"] = json!("Add only results requested by the owner in this steering message. Keep repairs and prerequisites in tasks for the existing outcomes. Keep every previous outcome with its original id and statement. You can omit the statement for a known id. A dropped or rewritten outcome refuses the whole amendment; repeating a refused amendment does not apply it. Prefer targeted changes to carry prior outcomes automatically. A confirmed owner exclusion in the steering snapshot allows a full amendment to remove the named outcomes and checks bound exclusively to them.");
        let mut outcome = plan["properties"]["outcomes"]["items"].clone();
        outcome["required"] = json!(["id", "statement"]);
        outcome["properties"]
            .as_object_mut()
            .ok_or(Error::Forbidden)?
            .remove("deferred_by");
        let mut plan_source = source.clone();
        plan_source["description"] = json!("Exact owner message request from the steering prompt or the worker-report source_request from the current report prompt. For worker reports use changes and keep the accepted outcomes and their verification requirements.");
        tools.push(json!({"name":"steer_plan",
            "description":"Amend never-claimed work in the executing plan. Prefer changes for a targeted amendment: the runtime carries all other tasks, outcomes, and verification unchanged. For a worker-report turn, amend only work affected by the new evidence or end the turn to wait. Steering cannot change routing or claimed work. For a handed owner message, use the offered stop tool when running work must stop and await settlement. Link subsequent repairs to the affected steps. Use plan for an owner-sourced editable replacement, including confirmed outcome exclusions from the live snapshot. Preserve the remaining tasks, dependencies, and verification inputs. Submit the proposal before telling the owner the plan changed. Independent review and verification still run normally.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["source_request","request_key","expected_plan"],
                "anyOf":[{"required":["changes"]},{"required":["plan"]}],
                "not":{"required":["plan","changes"]},
                "properties":{"source_request":plan_source,"request_key":key,
                    "expected_plan":{"type":"string","minLength":64,"maxLength":64,
                        "description":"Current plan digest from the task context, steering snapshot or last amendment receipt."},
                    "invalidate_outcomes":{"type":"array","minItems":1,"maxItems":32,"description":"When this exact owner message changes the requirement or invalidates evidence for an existing ready-action outcome, list only those affected outcomes. Keep independent evidence for every other outcome.",
                        "items":{"type":"object","additionalProperties":false,"required":["outcome","reason"],"properties":{
                            "outcome":{"type":"string","minLength":1,"maxLength":64,"description":"Exact plan outcome ID."},
                            "reason":{"type":"string","minLength":1,"description":"What changed in this owner message and why the prior evidence no longer applies. Aim for 1000 characters or fewer."}
                        }}},
                    "changes":{"type":"object","additionalProperties":false,
                        "description":"Change named tasks, add new outcomes, or adjust the execution worker limit and intermediate review policy. Unmentioned tasks, outcomes and checks remain in the plan.",
                        "not":{"enum":[{}]},
                        "properties":{
                            "max_parallel_workers":plan["properties"]["max_parallel_workers"],
                            "review_policy":plan["properties"]["review_policy"],
                            "upsert_tasks":{"type":"array","minItems":1,"maxItems":64,
                                "description":"Full nodes for only the tasks to add or edit. Use an existing unclaimed id to edit in place, or a fresh id to append. Omit complexity, work_kind, provider, model and model_reason: existing routing is kept and fresh tasks use model auto. Explicit routing changes are refused.",
                                "items":upsert_node},
                            "cancel_tasks":{"type":"array","minItems":1,"maxItems":64,
                                "description":"Exact ids of unclaimed tasks to cancel. Update remaining dependencies and retain outcome coverage.",
                                "items":plan["properties"]["tasks"]["items"]["properties"]["id"]},
                            "add_outcomes":{"type":"array","minItems":1,"maxItems":32,
                                "description":"New owner-requested outcomes only. Supply each new id and statement and cover it in a task's delivers, or explicitly defer it.",
                                "items":outcome}
                        }},
                    "plan":plan},
                "examples":[{"source_request":"owner-message","request_key":"amend-pending",
                    "expected_plan":"0".repeat(64),
                    "changes":{"upsert_tasks":[{"id":"follow_up","role":"general",
                        "objective":"Add the requested regression test.", "dependencies":["delivered"], "scope":["tests"],
                        "competencies":["testing"], "delivers":["added_regression"]}],
                        "add_outcomes":[{"id":"added_regression","statement":"The requested regression test passes."}]}}]
            }}));
        tools.push(json!({"name":"steer_worker_stop",
            "title":"Stop worker for replan",
            "description":"During live steering, stop one exact running execution worker when the current owner message requires replanning. This revokes that worker's authority and cancels its waits and supervised commands. It does not roll back changes, accept a result, or stop siblings. The runtime pauses new claims and returns to ordinary planning at the safe boundary; do not amend the stopped node with steer_plan. A receipt with settled=false confirms the stop was requested, not that the process ended. An exact retry is safe; never substitute a different attempt for a stale target.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["source_request","request_key","node","assignment_ref","attempt","reason"],
                "properties":{"source_request":source,"request_key":key,
                    "node":{"type":"string","minLength":1,"maxLength":128,"description":"Exact running node from live_attempts."},
                    "assignment_ref":{"type":"string","minLength":1,"maxLength":128,"description":"Exact assignment_ref for that live node."},
                    "attempt":{"type":"string","minLength":1,"maxLength":128,"description":"Exact attempt for that live assignment."},
                    "reason":{"type":"string","minLength":1,"description":"Short reason shown to the owner; do not include credentials or private output. Aim for 400 characters or fewer."}}}}));
        tools.push(json!({"name":"steer_worker",
            "description":"Queue instructions on the exact live execution attempt, without granting scope or changing its assignment. The receipt confirms admission, not delivery; a completed attempt is refused and a later attempt never inherits the instruction.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["source_request","request_key","attempt","text"],
                "properties":{"source_request":source,"request_key":key,
                    "attempt":{"type":"string","minLength":1,"maxLength":128,
                        "description":"Exact live attempt from the steering snapshot."},
                    "text":{"type":"string","minLength":1,
                        "description":"English instruction within the current assignment's authority. Aim for 4000 characters or fewer."}}}}));
    }
    if role == "coordinator" && stage == Some("technical_recovery") {
        tools.retain(|t| active_steering_read(t["name"].as_str().unwrap_or_default()));
        // The channel checks membership against the current packet. This stage
        // catalogue describes the choices for both full and description-only hosts.
        let strategies = "Use resume_review when offered after an owner pause or service interruption to continue the interrupted independent review on its existing plan and checkout. Use targeted_repair only when available_recovery_strategies explicitly offers it for review_findings_require_coordinator or review_cycle_limit. It reuses the existing plan for owned findings. Authorize the displayed repair assignments and evidence requests only if their distribution fits. Explain the correction in reason. To change the distribution choose repair. Independent review and mandatory checks still apply. Use repair to revise remaining work in the same plan on current routes. escalate_route requests stronger qualified worker routes, consult requests senior advice, and reassign changes the decomposition and requests another qualified coordinator route.";
        let guidance = "State the changed hypothesis and how to verify it. Identify the new evidence or changed requirement and which prior result it invalidates. Retain independent completed work. For technical_delivery_scope omit strategy. Only facts.retry=true permits retry. Cite one exact facts.references entry in reason and explain the changed premise and concrete next step in at least four additional words. Otherwise use ask_owner for a specific missing input, access boundary or scope decision. Never offer a retry menu or waive verification.";
        tools.push(json!({
            "name":"runtime_recovery_decide",
            "description":format!("Decide this exact technical recovery in the current task. When offered strategies, choose decision=retry and one offered strategy. {strategies} In reason, explain the changed approach. {guidance} Execution, custody and permission checks remain runtime-owned. For other coordinator-recovery and checkout packets, select the offered retry or checkout action and explain the grounded next approach. These packets refuse ask_owner. Genuine owner work decisions use the ordinary question route during planning. For other packets that offer an owner decision, select ask_owner and author the complete question and choices in the task language. Use each exact action ID in that packet once, preferably in the listed order (the runtime restores that order), and describe each consequence accurately. The tool records the decision without performing the action or granting consent."),
            "inputSchema":{"type":"object","additionalProperties":false,"required":["decision","reason"],
                "if":{"required":["strategy"]},
                "then":{"properties":{"decision":{"enum":["retry"]}},"not":{"required":["question"]}},
                "else":{"if":{"properties":{"decision":{"enum":["ask_owner"]}},"required":["decision"]},
                    "then":{"required":["question"]},"else":{"not":{"required":["question"]}}},
                "properties":{
                    "decision":{"type":"string","enum":["ask_owner","retry","keep_both","preserve_separate"],
                        "description":"ask_owner requests a decision from the owner. Other decisions are allowed only when named as the available action for this turn."},
                    "strategy":{"type":"string","enum":["repair","targeted_repair","resume_review","escalate_route","consult","reassign"],"description":format!("Required with decision=retry when this exact packet offers available_recovery_strategies. Choose one offered strategy. {strategies} Omit for packets without strategies and for other decisions. Runtime permission, route availability, budget, effect and verification gates still apply.")},
                    "reason":{"type":"string","minLength":1,"pattern":"\\S",
                        "description":format!("Explain which retained observation supports this decision and why it fits the existing limits. For a recovery strategy, give concrete guidance. {guidance} Omit credentials and private command output. Aim for 800 characters or fewer.")},
                    "question":{"type":"object","additionalProperties":false,"required":["text","options"],
                        "properties":{
                            "text":{"type":"string","minLength":1,"description":"Author a one-line question about this exact blocker in the task language. Aim for 240 characters or fewer."},
                            "description":{"type":"string","minLength":1,"description":"Explain the facts, limits and consequences the owner needs to decide. Use exact paths in backticks. Aim for 3997 characters or fewer."},
                            "options":{"type":"array","minItems":1,"maxItems":8,"items":{
                                "type":"object","additionalProperties":false,"required":["action","label"],
                                "properties":{
                                    "action":{"type":"string","minLength":1,"maxLength":128,"description":"Exact offered action ID from the runtime packet."},
                                    "label":{"type":"string","minLength":1,"description":"Author a concise owner-facing label in the task language. Aim for 1000 characters or fewer."},
                                    "detail":{"type":"string","minLength":1,"description":"Author the concrete consequence of this choice in the task language. Aim for 1000 characters or fewer."}
                                }
                            }},
                            "recommended":{"type":"string","minLength":1,"maxLength":128,"description":"Exact action ID matching your recommendation, when warranted."}
                        }
                    }
                }
            }
        }));
    }
    if role == "coordinator" && stage == Some("owner_decision") {
        let mut question = tools
            .iter()
            .find(|t| t["name"] == "user_question_request")
            .cloned()
            .ok_or(Error::Forbidden)?;
        let original = &question["inputSchema"]["properties"];
        question["inputSchema"] = json!({
            "type":"object","additionalProperties":false,
            "required":["request_key"],
            "if":{"required":["worker_question_ref"]},
            "then":{"not":{"anyOf":[{"required":["question"]},{"required":["options"]},
                {"required":["recommended"]},{"required":["description"]},{"required":["owner_action"]}]}},
            "else":{"required":["question","options","recommended"]},
            "properties":{"question":original["question"],"options":original["options"],
                "description":original["description"],"recommended":original["recommended"],
                "request_key":original["request_key"],"owner_action":original["owner_action"],
                "worker_question_ref":{"type":"string","minLength":1,"maxLength":128,
                    "description":"Exact worker question proposal from this consultation. Select it to ask the owner the original question or batch."}}
        });
        question["inputSchema"]["properties"]["question"]["description"] =
            json!("Pose one clear, short question about this blocked node in the resolved task language. In description, give the context the owner needs, including exact paths in backticks for verified files the owner must inspect. Aim for 4000 characters or fewer.");
        question["inputSchema"]["properties"]["options"]["description"] =
            json!("Meaningful choices, with labels and any details in the resolved task language.");
        question["inputSchema"]["properties"]["recommended"]["description"] =
            json!("One recommended choice, by its 1-based position in options.");
        owner_decision_fields(&mut question["inputSchema"]);
        question["description"] = json!("Ask the owner about this turn's scoped decision. For a live worker proposal, select its exact worker_question_ref and let the runtime publish the retained questions. For a failed node, ask one concrete question in the task language with context, meaningful options and one recommendation. End the turn after the call commits.");
        tools.retain(|t| active_steering_read(t["name"].as_str().unwrap_or_default()));
        for t in &mut tools {
            if t["name"] == "read_source" {
                t["inputSchema"]["properties"]["source_ref"]["description"] = json!("Exact ref from this task's list_sources or capsule as described above. For prior decision evidence page <question_id>:question and <question_id>:answer with direct calls, not read_batch. Follow next_offset until null for both.");
                t["inputSchema"]["properties"]["offset"]["maximum"] = json!(i64::MAX);
            }
        }
        // Keyed by content digest like every tool; found by its advertised name.
        let retry = snapshot()["tools"]
            .as_object()
            .and_then(|tools| tools.values().find(|t| t["name"] == "owner_decision_retry"))
            .cloned()
            .ok_or(Error::Forbidden)?;
        tools.extend([question, retry]);
        tools.push(json!({
            "name":"worker_question_resolve","title":"Resolve worker question",
            "description":"Give the proposing worker an evidence-backed answer or safe next step within existing authority. This is a coordinator answer and cannot grant owner consent. Use only for the live worker proposal in the current consultation. End the turn after the call commits.",
            "inputSchema":{"type":"object","additionalProperties":false,
                "required":["worker_question_ref","answer","request_key"],"properties":{
                    "worker_question_ref":{"type":"string","minLength":1,"maxLength":128,"description":"Exact worker proposal from this consultation."},
                    "answer":{"type":"string","minLength":1,"description":"English answer or next step for the worker. Use exact evidence and preserve existing authority. Aim for 4000 characters or fewer."},
                    "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Stable request key for this disposition."}
                }}
        }));
    }
    if role == "worker" {
        if let Some(tool) = tools.iter_mut().find(|t| {
            t["name"] == "result_submit"
                && t["inputSchema"]["properties"]["checks"]["items"]["properties"]["tool_call_ref"]
                    .is_object()
        }) {
            let rule = "For an inline shell the runtime cannot verify as a check: cite the original failure as failed, not the exit-0 rerun as passed. The runtime can close only that failure's history when the latest exact rerun has complete output and binds to the submitted checkout or unchanged work set. Describe both runs in the report. Run the real check directly for a verified pass.";
            let description = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("{description} {rule}"));
            let checks = &mut tool["inputSchema"]["properties"]["checks"];
            checks["title"] = json!("passed/failed require this attempt's command_run or outside_command tool_call_ref. Put project_read and manual observations in the report. Keep blocked checks with blockers.");
            checks["items"]["properties"]["tool_call_ref"]["title"] =
                json!("Never empty. For project_read alone use checks=[] unless an actual check was blocked");
            let outcome = &mut checks["items"]["properties"]["outcome"]["description"];
            let description = outcome.as_str().unwrap_or_default();
            *outcome = json!(format!("{description} {rule}"));
        }
    }
    if role == "worker" && stage == Some("execution") {
        if let Some(tool) = tools.iter_mut().find(|t| t["name"] == "read_capsule") {
            let description = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("{description} The execution capsule shows outstanding required report reads in result_preflight.required_reports. Follow next_cursor with a direct read_report call or read the listed character ranges."));
        }
    }
    if role == "worker" && stage == Some("review") {
        for tool in &mut tools {
            if tool["name"] == "read_capsule" {
                tool["inputSchema"]["properties"]["review_coverage"] = json!({"type":"boolean",
                    "description":"True returns one bounded page of the latest review packet's coverage against current checkout bytes. Use next_cursor until null. Counts and all_page_versions_read describe this page. Only a single page containing the full packet can report all_current_versions_read. Status is advisory. Omit for the normal capsule."});
                tool["inputSchema"]["properties"]["coverage_cursor"] = json!({
                    "type":"string","minLength":1,"maxLength":80,
                    "description":"Exact next_cursor from review_coverage on this assignment and packet. Requires review_coverage=true. After a checkout or packet change, start again without a cursor."
                });
            } else if tool["name"] == "read_report" {
                let description = tool["description"].as_str().unwrap_or_default();
                tool["description"] = json!(format!("{description} Begin with report_id or continue with the exact next_cursor shown in the first review_coverage page. Follow the linked pages through the final page."));
            } else if tool["name"] == "result_submit" {
                let description = tool["description"].as_str().unwrap_or("");
                tool["description"] = json!(format!("{description} Call read_capsule with review_coverage=true and pass next_cursor as coverage_cursor until null. Use project_read for read_required and skip current_read."));
            }
        }
    }
    for tool in &mut tools {
        if matches!(
            tool["name"].as_str(),
            Some("command_run" | "outside_command")
        ) {
            let description = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("{description} On a host command TMPDIR and CORTEX_COMMAND_TMPDIR point to the same invocation-scoped scratch, which is removed when the command ends. For a generate-then-read workflow, write the artifact to an authorized path in the current checkout and give project_read that project-relative path in a later call."));
            if let Some(argv) = tool["inputSchema"]["properties"].get_mut("argv") {
                let note = BATCH_COMMANDS_NOTE;
                let current = argv["description"].as_str().unwrap_or_default();
                argv["description"] = json!(format!("{current} {note}"));
            }
        }
    }
    if tools.iter().any(|tool| tool["name"] == "read_batch") {
        for tool in &mut tools {
            if tool["name"] == "project_read" {
                let description = tool["description"].as_str().unwrap_or_default();
                tool["description"] = json!(format!("{description} Omit metadata_only and property_names for ordinary files and directories. During review, read the exact .env.example template as ordinary text. Use metadata_only=true only for credential files. When you need several files or ranges, request them together in one read_batch call (up to 8 project_read members) instead of one call per file."));
            }
        }
    }
    if role == "worker"
        && matches!(stage, Some("execution" | "review"))
        && tools.iter().any(|tool| {
            matches!(
                tool["name"].as_str(),
                Some("command_run" | "outside_command")
            )
        })
    {
        for tool in &mut tools {
            if tool["name"] == "outside_command" {
                tool["inputSchema"]["properties"]["cwd"]["description"] = json!("Absolute working directory. Omit cwd to use the assigned checkout. A check for a private worktree needs a receipt bound to that worktree.");
            }
            if matches!(
                tool["name"].as_str(),
                Some("command_run" | "outside_command")
            ) {
                tool["inputSchema"]["properties"]["allow_wait"] = json!({"type":"boolean",
                    "description":"True for a potentially long foreground command. If the reply is running, copy its tool_call_ref into command_wait and choose a fresh request_key for that wait. End the turn if command_wait replies waiting. This keeps the actual command under Cortex supervision and leaves permission checks in force. Do not launch a detached shell wrapper or poll for a result."});
                let desc = tool["description"].as_str().unwrap_or_default().replace(
                    "Use command_status on this channel until settled.",
                    "Use command_wait for a live command you need to finish. End the turn if the reply is waiting.",
                );
                tool["description"] = json!(format!("{desc} For long commands, select allow_wait and hand the returned running reference to command_wait."));
            }
        }
        tools.push(json!({"name":"command_wait","title":"Wait for a command",
            "description":"Select one command already started on this assignment's channel. A waiting reply means end the turn now; Cortex will resume this assignment once with the outcome. A terminal reply can be used immediately; it reports the command outcome, not whether the command passed. An outside command without allow_wait can only be observed after it settles. No command is started or restarted by this call.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["tool_call_ref","request_key"],
                "properties":{"tool_call_ref":{"type":"string","minLength":1,"maxLength":128,"description":"Exact reference returned by command_run or outside_command on this channel."},
                    "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Choose a fresh request_key for the first wait call. Copy only tool_call_ref from the launch; the launch request_key identifies a different operation. Reuse the wait key only when retrying the identical wait."}}}}));
    }
    if role == "coordinator" {
        for tool in &mut tools {
            if tool["name"] == "synthesis_submit" {
                tool["inputSchema"]["properties"]["outcomes"]["items"]["properties"]["evidence"]["description"] =
                    json!("For each done outcome, state the observed result that satisfies this requirement and cite the exact retained report ID, verified check, or delivered artifact that shows it. Use evidence from the current work or evidence the runtime retained for it. An assertion that the outcome is done does not describe the evidence. Aim for 500 characters or fewer.");
                let gaps = &mut tool["inputSchema"]["properties"]["not_verified"];
                gaps["items"]["properties"]["item"]["title"] =
                    json!("Copy each required_not_verified name verbatim from the reconciling capsule, including on the first call");
                let description = gaps["description"].as_str().unwrap_or_default();
                gaps["description"] = json!(format!(
                    "Before submitting, include every required_not_verified name from the current capsule. Check retained reports and runtime limits for additional gaps if the list is clipped or absent. On retry include all_required_not_verified when supplied, keeping recognized entries and adding every missing name. {description}"
                ));
            }
            let guidance = match tool["name"].as_str() {
                Some("user_question_request") => "Write the question and every option label and description in the currently selected chat language. Preserve exact quoted evidence and command arguments.",
                Some("answer_submit" | "synthesis_submit") => "Write owner-facing prose and any unresolved verification descriptions in the currently selected chat language. Preserve exact quoted evidence, command arguments and evidence identifiers.",
                _ => continue,
            };
            let description = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("{description} {guidance}"));
        }
    }
    if role != "worker" || !matches!(stage, Some("execution" | "review")) {
        tools.retain(|tool| tool["name"] != "external_job_wait");
    }
    for tool in &mut tools {
        if tool["name"] == "command_status" {
            let description = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("{description} This lookup is local to the current channel. A command reference quoted in a predecessor's report, capsule or result is historical evidence, not a status handle for this channel. Read the report's bounded command summary instead; an explicitly authorized output page can supply only the references its structured metadata makes available. Do not probe historical references or rerun a command to obtain a new handle."));
            tool["inputSchema"]["properties"]["tool_call_ref"]["description"] = json!("Exact structured tool_call_ref returned by command_run or outside_command on this current channel. A predecessor or other assignment's reference cannot be used here, even within the same task and service invocation. Read its retained report summary or an explicitly authorized output page instead.");
        }
        if tool["name"] == "read_large_output" {
            let description = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("{description} Use a raw output ID only within your authorized output scope. A citation in a published report does not transfer access. Read the report with read_report for its bounded command summary or other authorized evidence references. When publishing a report, include that summary and any evidence readers can access. For command_status, copy only the structured tool_call_ref supplied for a bound receipt on this channel. When command_reference_available is false, there is no callable reference on the page."));
        }
        if tool["name"] == "result_submit" {
            describe_result_language(tool);
            let blocker = &mut tool["inputSchema"]["properties"]["blocker"];
            if blocker["properties"]["capability"].is_object() {
                blocker["if"] = json!({"required":["kind"],"properties":{"kind":{"enum":["tool_unavailable"]}}});
                blocker["then"] = json!({"required":["capability"]});
                let kind = &mut blocker["properties"]["kind"]["description"];
                *kind = json!(format!("{} For tool_unavailable, blocker.capability is required and must identify the exact missing capability. An execution attempt's tool_unavailable is refused while the attempt observed no failure (a failed or refused tool call, a denied permission, a failed command or a resource wait): continue the work instead.", kind.as_str().unwrap_or_default()));
            }
        }
    }
    tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    if role == "coordinator" && stage == Some(conflict::STAGE) {
        tools.retain(|t| {
            t["name"] == conflict::ASSIGN
                || active_steering_read(t["name"].as_str().unwrap_or_default())
        });
    }
    for tool in &mut tools {
        if let Some(note) = tool["name"].as_str().and_then(nested_sandbox_note) {
            let description = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("{description} {note}"));
        }
    }
    let submits_result = tools.iter().any(|tool| tool["name"] == "result_submit");
    if let Some(report) = tools.iter_mut().find(|t| t["name"] == "write_report") {
        let required = report["inputSchema"]["required"]
            .as_array()
            .ok_or(Error::Forbidden)?
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let handoff = if submits_result {
            " Pass the exact returned report_id as the report string in this attempt's result_submit with a distinct request_key. For inline Markdown skip draft publication."
        } else {
            ""
        };
        let description = report["description"].as_str().unwrap_or_default();
        report["description"] = json!(format!(
            "{description} Required fields are {required}.{handoff}"
        ));
    }
    describe_batch_members(&mut tools);
    Ok(tools)
}

// Match native_publication_language::mismatch_field across the resolved worker
// schemas. Preserve literal evidence and leave fixed blocker enums alone.
fn describe_result_language(tool: &mut Value) {
    let description = tool["description"].as_str().unwrap_or_default();
    tool["description"] = json!(format!(
        "{description} Write the summary, report and other authored prose in English regardless of the chat language. Preserve exact quotations, paths, commands and identifiers."
    ));
    let properties = &mut tool["inputSchema"]["properties"];
    for path in [
        "/summary",
        "/report",
        "/report_title",
        "/blocker/properties/detail",
        "/remaining/items",
        "/checks/items/properties/name",
        "/checks/items/properties/blocker",
        "/checks/items/properties/probe_withdrawn",
        "/not_covered/items/properties/item",
        "/not_covered/items/properties/reason",
        "/findings/items/properties/fix",
        "/goal_coverage/items/properties/note",
    ] {
        if let Some(field) = properties.pointer_mut(path) {
            let description = field["description"].as_str().unwrap_or_default();
            field["description"] = json!(format!("{description} Write prose in English."));
        }
    }
}

/// Derive the discriminated member schemas after role and stage narrowing.
pub fn describe_batch_members(tools: &mut [Value]) {
    const REQUIRED_REPORT: &str = "Use direct read_report calls for required reports and required report sections, including continuation pages.";
    let Some(batch) = tools.iter().position(|tool| tool["name"] == "read_batch") else {
        return;
    };
    let mut schema = tools[batch]["inputSchema"].clone();
    let items = &mut schema["properties"]["calls"]["items"];
    let allowed = items["properties"]["tool"]["enum"].as_array().unwrap();
    let members: Vec<_> = allowed
        .iter()
        .filter_map(|name| {
            let tool = tools.iter().find(|tool| tool["name"] == *name)?;
            Some((name.clone(), tool["inputSchema"].clone()))
        })
        .collect();
    items["properties"]["tool"]["enum"] =
        json!(members.iter().map(|(name, _)| name).collect::<Vec<_>>());
    items["properties"]["arguments"]["description"] = json!(
        "Use the member schema in inputSchema.properties.calls.items.allOf under then.properties.arguments."
    );
    if members.iter().any(|(name, _)| name == "read_report") {
        items["properties"]["arguments"]["description"] = json!(format!(
            "{REQUIRED_REPORT} {}",
            items["properties"]["arguments"]["description"]
                .as_str()
                .unwrap()
        ));
    }
    // JSON Schema clients see the complete member contract. The generic Cortex
    // validator checks the envelope; native batch preflight validates the same
    // member schema after the request bounds and can name the selected tool.
    items["allOf"] = json!(members
        .iter()
        .map(|(name, arguments)| {
            let mut branch = json!({
                "if":{"required":["tool"],"properties":{"tool":{"enum":[name]}}},
                "then":{"properties":{"arguments":arguments}}
            });
            if name == "read_report" {
                branch["description"] = json!(REQUIRED_REPORT);
            }
            branch
        })
        .collect::<Vec<_>>());
    if ["list_reports", "list_sources"].iter().all(|member| {
        members
            .iter()
            .any(|(name, _)| name.as_str() == Some(*member))
    }) {
        schema["examples"] = json!([{"calls":[
            {"id":"reports","tool":"list_reports","arguments":{"limit":1}},
            {"id":"sources","tool":"list_sources","arguments":{"limit":1}}
        ]}]);
    } else {
        schema.as_object_mut().unwrap().remove("examples");
    }
    let output_member = members.iter().any(|(name, _)| name == "read_large_output");
    if !output_member {
        if let Some(description) = schema["properties"]["calls"]["description"].as_str() {
            schema["properties"]["calls"]["description"] = json!(description.replace(
                "A read_large_output page is shortened to fit inline and never spilled again; continue with next_offset on the original ID. ",
                "For a deferred result use an individual call to its original tool, or a smaller inline page. "));
        }
    }
    tools[batch]["inputSchema"] = schema;
    let names = members
        .iter()
        .filter_map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let report_guidance = if members.iter().any(|(name, _)| name == "read_report") {
        format!("{REQUIRED_REPORT} ")
    } else {
        String::new()
    };
    let mut description = format!("{report_guidance}Run independent read-only Cortex reads in one bounded JSON call. Batchable members: {names}. Each member uses its exact schema and keeps its direct authorization and path rules. Preflight checks every member before any runs; eligible reads may overlap. Only inline project_read items add read coverage. Use direct project_read or smaller inline pages when coverage is required. No evaluator, mutations, commands, questions, submissions, requests, external tools or recursion. Current authority is rechecked between reads and before delivery; authority loss withholds every body. A deferred item is a normal outcome pending retrieval. An item error or an unrun member makes the envelope incomplete and an MCP error. Images require a direct individual call for coverage.");
    description.push_str(if output_member {
        " Read a deferred text result with read_large_output using its exact large_output_id. A batched read_large_output page can be shortened to fit inline; continue with next_offset on the original ID until null."
    } else {
        " For a deferred text result call the original member tool directly with the same arguments, or request smaller inline pages; this channel offers no retained-output batch member."
    });
    tools[batch]["description"] = json!(description);
}
fn workspace_task_proposals() -> [Value; 2] {
    fn proposal(edit: bool) -> Value {
        let mut properties = json!({
            "project_id":{"type":"string","minLength":1,"maxLength":128,"description":"Exact ID of the current task's registered Workspace project. Omit to use that project. Other projects cannot be changed from this session."},
            "request_key":{"type":"string","minLength":1,"maxLength":128,"description":"Unique proposal identity for this source task. A duplicate never applies again and cannot change the proposed payload."},
            "title":{"type":"string","minLength":1,"maxLength":200,"description":"Task title. Required for creation; omit on edit to keep the title."},
            "description":{"type":"string","minLength":1,"maxLength":500000,"description":"Full task request. Required for creation; omit on edit to keep the request. Aim for 32000 characters or fewer."},
            "attachments":{"type":"array","maxItems":8,"description":"Complete replacement attachment list for this draft. Each file is validated and retained with the draft; omit on edit to keep existing attachments.","items":{"type":"object","additionalProperties":false,"required":["name","mimeType","data"],"properties":{"name":{"type":"string","minLength":1,"maxLength":255},"mimeType":{"type":"string","minLength":1,"maxLength":100},"data":{"type":"string","maxLength":5592408}}}},
            "checkout":{"type":"string","enum":["main","worktree"],"description":"Project folder or a separate worktree. For sprint creation the saved sprint checkout takes precedence; an explicit different selection is refused."},
            "settings":{"type":"object","additionalProperties":false,"required":["model","effort","mode","language"],"description":"Optional full task settings. Omit to leave them unchanged on edit or use defaults on creation.","properties":{
                "model":{"type":"string","minLength":1,"maxLength":256},
                "effort":{"type":"string","maxLength":80},
                "mode":{"type":"string","enum":["development","guarded","auto"]},
                "language":{"type":"string","enum":["auto","en","ru"]}
            }}
        });
        let required = if edit {
            properties["task_id"] = json!({"type":"string","minLength":1,"maxLength":128,"description":"Exact saved Workspace task ID. Started tasks accept title-only changes."});
            properties["expected_version"] = json!({"type":"string","pattern":"^(?:[1-9][0-9]{0,18}|rename_[0-9a-f]{64})$","minLength":1,"maxLength":71,"description":"Exact task version from the Workspace or, for a started title rename, read_workspace_item.rename_version."});
            json!(["request_key", "task_id", "expected_version"])
        } else {
            properties["sprint_id"] = json!({"type":"string","minLength":1,"maxLength":128,"description":"Exact ID of an open sprint with created tasks in this project. Omit to create a standalone draft."});
            json!(["request_key", "title", "description"])
        };
        let mut input = json!({"type":"object","additionalProperties":false,"required":required,"properties":properties});
        if edit {
            input["anyOf"] = json!([{"required":["title"]},{"required":["description"]},{"required":["attachments"]},{"required":["settings"]},{"required":["checkout"]}]);
        }
        json!({
            "name":if edit {"workspace_task_edit_propose"} else {"workspace_task_create_propose"},
            "title":if edit {"Propose editing a Workspace draft"} else {"Propose creating a Workspace draft"},
            "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
            "description":if edit {
                "Apply exact changes to a saved draft at its current version, inside or outside a sprint, or an owner-visible title rename on a kept started task. These start no work, so the runtime applies them without an owner question and shows the change in the task conversation. An attachments field replaces the complete saved attachment list; omitted fields stay unchanged. Keeps sprint membership. Started tasks accept title only; this never starts work, changes settings, or changes the sprint graph."
            } else {
                "Create one exact new draft in this project, inside or outside a sprint. A draft outside a sprint starts no work, so the runtime saves it without an owner question and shows it in the task conversation. A sprint's existing queue may start a new member, so adding to a sprint has no effect without the owner's Allow once, including in Auto mode."
            },
            "inputSchema":input
        })
    }
    [proposal(false), proposal(true)]
}

pub fn active_steering_read(name: &str) -> bool {
    matches!(
        name,
        "tools_discover"
            | "read_batch"
            | "read_capsule"
            | "read_report"
            | "list_reports"
            | "read_workspace_item"
            | "read_skill"
            | "list_project_skills"
            | "list_sources"
            | "read_source"
            | "project_read"
    )
}

#[cfg(test)]
#[test]
fn parallel_scope_request_describes_the_worker_checkpoint_only_on_execution() {
    let tools = catalogue("worker", Some("worker-backend-dev"), Some("execution")).unwrap();
    let scope = tools.iter().find(|t| t["name"] == "scope_request").unwrap();
    let description = scope["description"].as_str().unwrap();
    assert!(description.contains("siblings continue"));
    assert!(description.contains("Neither route grants access"));
    assert!(description.contains("access_request"));
    for name in ["replan_request", "escalation_request"] {
        let proposal = tools.iter().find(|t| t["name"] == name).unwrap();
        assert!(proposal["description"]
            .as_str()
            .unwrap()
            .contains("Independent work continues"));
    }
    let tools = catalogue("coordinator", None, None).unwrap();
    let scope = tools.iter().find(|t| t["name"] == "scope_request").unwrap();
    assert!(!scope["description"]
        .as_str()
        .unwrap()
        .contains("siblings continue"));
}

#[cfg(test)]
#[test]
fn coordinator_replan_distinguishes_check_gaps_from_unfinished_work() {
    let tools = catalogue("coordinator", None, None).unwrap();
    let replan = tools
        .iter()
        .find(|t| t["name"] == "replan_request")
        .unwrap();
    let description = replan["description"].as_str().unwrap();
    assert!(description.contains("only if the owner requested it"));
    assert!(description.contains("requested result at real risk"));
    assert!(description.contains("synthesis_submit.not_verified"));
    assert!(description.contains("once all outcomes are met"));
}

#[cfg(test)]
#[test]
fn external_job_wait_is_scoped_to_workers_with_project_reads() {
    for (role, profile, stage, expected) in [
        ("worker", Some("worker-general"), Some("execution"), true),
        ("worker", Some("worker-code-reviewer"), Some("review"), true),
        ("worker", Some("worker-explorer"), Some("execution"), true),
        (
            "worker",
            Some("worker-senior-consultant"),
            Some("execution"),
            false,
        ),
        ("worker", Some("worker-general"), None, false),
        ("coordinator", None, None, false),
    ] {
        let tools = catalogue(role, profile, stage).unwrap();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "external_job_wait");
        assert_eq!(tool.is_some(), expected, "{profile:?} {stage:?}");
        if let Some(tool) = tool {
            let schema = &tool["inputSchema"];
            let mut args =
                json!({"path":"jobs/status.jsonl","run_id":"run-7","request_key":"watch-7"});
            assert!(validate(schema, &args).is_ok());
            args["timeout_seconds"] = json!(3600);
            assert!(validate(schema, &args).is_ok());
            args["timeout_seconds"] = json!(3601);
            assert!(validate(schema, &args).is_err());
            args["timeout_seconds"] = json!(60);
            args["path"] = json!("jobs/status.txt");
            assert!(validate(schema, &args).is_err());
        }
    }
}

#[cfg(test)]
#[test]
fn fresh_plans_only_advertise_the_two_execution_bases() {
    let tools = catalogue("coordinator", None, None).unwrap();
    let plan = tools.iter().find(|t| t["name"] == "plan_submit").unwrap();
    let role = &plan["inputSchema"]["properties"]["plan"]["properties"]["tasks"]["items"]
        ["properties"]["role"];
    assert_eq!(
        role["enum"],
        json!(cortex_core::lifecycle::plan::PLANNABLE_ROLES)
    );
    for base in ["explorer", "general"] {
        assert!(validate(role, &json!(base)).is_ok());
    }
    for old in [
        "data-engineer",
        "code-reviewer",
        "build-verification",
        "senior-consultant",
    ] {
        assert!(validate(role, &json!(old)).is_err());
    }
}

#[cfg(test)]
#[test]
fn consultation_proposals_require_a_question_and_reason() {
    let coordinator = catalogue("coordinator", None, None).unwrap();
    let worker = catalogue("worker", Some("worker-general"), Some("execution")).unwrap();
    for tools in [coordinator, worker] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "escalation_request")
            .unwrap();
        let schema = &tool["inputSchema"];
        let question = "Can the retry distinguish a pending receipt from a committed write?";
        let reason = "The answer selects retry or reconciliation. The receipts observed so far lack a terminal state.";
        assert!(validate(schema, &json!({"request_key":"proposal","reason":reason})).is_err());
        assert!(validate(
            schema,
            &json!({"request_key":"proposal","question":question})
        )
        .is_err());
        assert!(validate(
            schema,
            &json!({"request_key":"proposal","reason":reason,"question":question})
        )
        .is_ok());
    }
}

#[cfg(test)]
#[test]
fn plan_advertises_an_explicit_competency_choice() {
    let tools = catalogue("coordinator", None, None).unwrap();
    let plan = tools.iter().find(|t| t["name"] == "plan_submit").unwrap();
    let node = &plan["inputSchema"]["properties"]["plan"]["properties"]["tasks"]["items"];
    let mut input = json!({"id":"study","role":"explorer","objective":"Compare manifest fields",
        "dependencies":[],"scope":["manifest"],"model":"auto"});
    assert!(validate(node, &input).is_err());
    input["competencies"] = json!([]);
    assert!(validate(node, &input).is_err());
    input["base_sufficiency_reason"] = json!(" \t ");
    assert!(validate(node, &input).is_err());
    input["base_sufficiency_reason"] =
        json!("The checked-in manifest provides both fields for a direct comparison.");
    assert!(validate(node, &input).is_ok());
    input
        .as_object_mut()
        .unwrap()
        .remove("base_sufficiency_reason");
    input["competencies"] = json!(["database"]);
    assert!(validate(node, &input).is_ok());
    input["competencies"] = json!(["technical writing"]);
    assert!(matches!(
        validate(node, &input),
        Err(Error::InvalidField {field, reason:"invalid_enum"}) if field == "arguments.competencies[0]"
    ));
    input["competencies"] = json!(["documentation"]);
    validate(node, &input).unwrap();
}

#[cfg(test)]
#[test]
fn worker_source_index_cursors_are_advertised_and_exclusive() {
    let catalogue = catalogue("worker", Some("worker-backend-dev"), Some("execution")).unwrap();
    let list_sources = catalogue
        .iter()
        .find(|tool| tool["name"] == "list_sources")
        .unwrap();
    let schema = &list_sources["inputSchema"];
    assert!(validate(schema, &json!({"answered_after":0,"limit":1})).is_ok());
    assert!(validate(schema, &json!({"constraint_after":"0","limit":1})).is_ok());
    assert!(validate(schema, &json!({"answered_after":0,"constraint_after":"0"})).is_err());
    assert!(validate(schema, &json!({"after":0,"constraint_after":"0"})).is_err());
}

#[cfg(test)]
#[test]
fn owner_decision_tools_are_only_offered_on_the_scoped_coordinator_channel() {
    let retry = |tools: &[Value]| tools.iter().any(|t| t["name"] == "owner_decision_retry");
    assert!(!retry(&catalogue("coordinator", None, None).unwrap()));
    assert!(!retry(
        &catalogue("coordinator", None, Some("active_steering")).unwrap()
    ));
    assert!(!retry(
        &catalogue("worker", Some("worker-backend-dev"), Some("execution")).unwrap()
    ));
    let tools = catalogue("coordinator", None, Some("owner_decision")).unwrap();
    assert!(retry(&tools));
    for name in ["list_sources", "read_source"] {
        assert!(tools.iter().any(|tool| tool["name"] == name));
    }
    assert!(!tools
        .iter()
        .any(|t| t["name"] == "plan_submit" || t["name"] == "project_edit"));
    let ask = tools
        .iter()
        .find(|t| t["name"] == "user_question_request")
        .unwrap();
    let schema = &ask["inputSchema"];
    assert!(validate(
        schema,
        &json!({"worker_question_ref":"wqc_fixture","request_key":"ref"})
    )
    .is_ok());
    assert!(validate(
        schema,
        &json!({"worker_question_ref":"wqc_fixture","request_key":"ref","question":"Rewrite it?"})
    )
    .is_err());
    assert!(validate(
        schema,
        &json!({"question":"Keep it?", "options":["Yes","No"],
        "recommended":1,"request_key":"ask"})
    )
    .is_ok());
    assert!(validate(
        schema,
        &json!({"question":"Keep it?", "options":["Yes"],
        "recommended":1,"request_key":"ask"})
    )
    .is_err());
    assert!(validate(schema, &json!({"question":"Keep it?","request_key":"ask"})).is_err());
    assert!(validate(
        schema,
        &json!({
            "question":"What should happen?","options":["Close","Continue"],
            "recommended":1,"request_key":"close","owner_action":"close_as_is"
        })
    )
    .is_ok());
    let worker_question = catalogue("worker", Some("worker-backend-dev"), Some("execution"))
        .unwrap()
        .into_iter()
        .find(|tool| tool["name"] == "ask_question")
        .unwrap();
    assert!(validate(
        &worker_question["inputSchema"],
        &json!({
            "question":"What should happen?","options":["Close","Continue"],
            "recommended":1,"request_key":"close","owner_action":"close_as_is"
        })
    )
    .is_err());
}

#[test]
fn coordinator_chooses_release_verification_itself() {
    let tools = catalogue("coordinator", None, None).unwrap();
    let set = tools
        .iter()
        .find(|t| t["name"] == "release_verification_set")
        .unwrap();
    let schema = &set["inputSchema"];
    assert!(validate(
        schema,
        &json!({"channel":"dev","reason":"Changes the desktop package."})
    )
    .is_ok());
    assert!(validate(schema, &json!({"channel":"project","reason":"x"})).is_err());
    assert!(validate(schema, &json!({"channel":"dev"})).is_err());
    let steering = catalogue("coordinator", None, Some("active_steering")).unwrap();
    assert!(!steering
        .iter()
        .any(|t| t["name"] == "release_verification_set"));
    let worker = catalogue("worker", Some("worker-general"), None).unwrap();
    assert!(!worker
        .iter()
        .any(|t| t["name"] == "release_verification_set"));
}

#[test]
fn the_coordinator_requests_a_stronger_route_and_the_runtime_decides() {
    let tools = catalogue("coordinator", None, None).unwrap();
    let tool = tools
        .iter()
        .find(|t| t["name"] == "coordinator_route_request")
        .unwrap();
    let schema = &tool["inputSchema"];
    let ok = json!({"request_key":"k","target":"effort","reason":"Wider than described."});
    assert!(validate(schema, &ok).is_ok());
    let tier = json!({"request_key":"k","target":"tier","target_tier":"deep",
        "reason":"Cross-module.","evidence":["r_0123456789ab"]});
    assert!(validate(schema, &tier).is_ok());
    // An unknown tier, target or evidence list is refused. (The runtime itself refuses
    // a tier request without target_tier, or a target_tier with another target.)
    assert!(validate(
        schema,
        &json!({"request_key":"k","target":"tier","target_tier":"light","reason":"x"})
    )
    .is_err());
    assert!(validate(
        schema,
        &json!({"request_key":"k","target":"max","reason":"x"})
    )
    .is_err());
    assert!(validate(schema, &json!({"request_key":"k","target":"model"})).is_err());
    assert!(validate(
        schema,
        &json!({"request_key":"k","target":"model","reason":"x","evidence":[]})
    )
    .is_err());
    assert!(validate(
        schema,
        &json!({"request_key":"k","target":"model","reason":"x","model":"opus"})
    )
    .is_err());
    // The tool is the coordinator's alone, and never part of a narrowed stage.
    for stage in [
        Some("active_steering"),
        Some("handoff"),
        Some("peer_coordination"),
    ] {
        let narrowed = catalogue("coordinator", None, stage).unwrap();
        assert!(
            !narrowed
                .iter()
                .any(|t| t["name"] == "coordinator_route_request"),
            "{stage:?}"
        );
    }
    let worker = catalogue("worker", Some("worker-general"), None).unwrap();
    assert!(!worker
        .iter()
        .any(|t| t["name"] == "coordinator_route_request"));
}

#[test]
fn phase_starts_require_only_a_request_key_on_an_ordinary_coordinator_channel() {
    let tools = catalogue("coordinator", None, None).unwrap();
    for name in ["start_review", "start_verification"] {
        let schema = &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
        assert!(validate(schema, &json!({"request_key":"phase"})).is_ok());
        assert!(validate(schema, &json!({})).is_err());
        assert!(validate(schema, &json!({"request_key":""})).is_err());
        assert!(validate(schema, &json!({"request_key":"phase","readiness_event":1})).is_err());
        for (role, profile, stage) in [
            ("coordinator", None, Some("active_steering")),
            ("coordinator", None, Some("technical_recovery")),
            ("worker", Some("worker-general"), Some("execution")),
            ("worker", Some("worker-code-reviewer"), Some("review")),
        ] {
            assert!(!catalogue(role, profile, stage)
                .unwrap()
                .iter()
                .any(|t| t["name"] == name));
        }
    }
}

#[test]
fn plan_submit_can_preauthorize_one_next_phase_with_a_plan() {
    let tools = catalogue("coordinator", None, None).unwrap();
    let schema = &tools.iter().find(|t| t["name"] == "plan_submit").unwrap()["inputSchema"];
    let mut plan = schema["examples"][0].clone();
    assert!(validate(schema, &plan).is_ok());
    plan["plan"]["tasks"][0]["context"] = json!({"facts":["a".repeat(417),"я".repeat(24000)]});
    for phase in ["review", "verification"] {
        plan["next_phase"] = json!(phase);
        assert!(validate(schema, &plan).is_ok());
        assert!(validate(schema, &json!({"request_key":"phase","next_phase":phase})).is_err());
    }
    let mut legacy = plan.clone();
    legacy["advance"] = json!("review");
    legacy["readiness_event"] = json!(1);
    assert!(validate(schema, &legacy).is_err());
    plan["next_phase"] = json!("completion");
    assert!(validate(schema, &plan).is_err());
}

#[test]
fn plan_prose_targets_allow_long_text_and_lists_but_keep_file_bounds() {
    let tools = catalogue("coordinator", None, None).unwrap();
    let schema = &tools.iter().find(|t| t["name"] == "plan_submit").unwrap()["inputSchema"];
    let mut plan = schema["examples"][0].clone();
    let entries = vec!["я".repeat(401); 13];
    let task = &mut plan["plan"]["tasks"][0];
    task["objective"] = json!("x".repeat(8001));
    task["context"] = json!({
        "facts":entries, "decisions":entries, "avoid":entries,
        "files":[{"path":"README.md","why":"x".repeat(6010)}]
    });
    validate(schema, &plan).unwrap();
    let context = &mut plan["plan"]["tasks"][0]["context"];
    context["facts"][0] = json!("");
    assert!(validate(schema, &plan).is_err());
    plan["plan"]["tasks"][0]["context"]["facts"] = json!(entries);
    plan["plan"]["tasks"][0]["context"]["files"] = json!(vec![json!({"path":"x"}); 13]);
    assert!(validate(schema, &plan).is_err());
}

#[test]
fn prose_targets_are_advertised_without_rejecting_long_submissions() {
    let coordinator = catalogue("coordinator", None, None).unwrap();
    let recovery = catalogue("coordinator", None, Some("technical_recovery")).unwrap();
    let worker = catalogue("worker", Some("worker-general"), Some("execution")).unwrap();
    let reviewer = catalogue("worker", Some("worker-code-reviewer"), Some("review")).unwrap();
    for (tools, name, path, target) in [
        (
            &coordinator,
            "plan_submit",
            "/plan/properties/tasks/items/properties/model_reason",
            300,
        ),
        (&coordinator, "user_question_request", "/question", 4000),
        (
            &coordinator,
            "user_question_request",
            "/why_only_owner",
            400,
        ),
        (&recovery, "runtime_recovery_decide", "/reason", 800),
        (&worker, "result_submit", "/summary", 4000),
        (
            &reviewer,
            "result_submit",
            "/findings/items/properties/fix",
            2000,
        ),
    ] {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        let field = tool["inputSchema"]["properties"].pointer(path).unwrap();
        assert!(field["description"]
            .as_str()
            .unwrap()
            .contains(&target.to_string()));
        assert!(field.get("maxLength").is_none());
        validate(field, &json!("я".repeat(target + 1))).unwrap();
        assert!(validate(field, &json!("")).is_err());
    }
}

/// First-attempt success: the plan tool ships a complete valid call whose outcome is
/// covered by a task's `delivers`, and says so where the model reads the contract.
#[test]
fn plan_submit_advertises_a_valid_example_that_covers_its_outcomes() {
    let tools = catalogue("coordinator", None, None).unwrap();
    let tool = tools.iter().find(|t| t["name"] == "plan_submit").unwrap();
    let plan_description = tool["description"].as_str().unwrap();
    assert!(plan_description.contains("Continue one plan"));
    let context = tools
        .iter()
        .find(|t| t["name"] == "task_get_context")
        .unwrap();
    let schema = &context["inputSchema"];
    assert!(validate(schema, &json!({"include_plan":true})).is_ok());
    assert!(validate(schema, &json!({"include_plan":"yes"})).is_err());
    assert!(plan_description.contains("coordinator owns the work strategy"));
    assert!(plan_description.contains("does not invent a decomposition"));
    let fields = &tool["inputSchema"]["properties"]["plan"]["properties"];
    assert_eq!(
        fields["execution_mode"]["enum"],
        json!(["fast", "collaborative", "deep"])
    );
    assert_eq!(fields["runtime_fusion"]["type"], json!("boolean"));
    let workers = &fields["max_parallel_workers"];
    assert_eq!(workers["type"], json!("integer"));
    assert_eq!(workers["minimum"], json!(1));
    assert_eq!(workers["maximum"], json!(64));
    assert_eq!(
        fields["review_policy"]["properties"]["intermediate"]["type"],
        json!("boolean")
    );
    let priority = &fields["tasks"]["items"]["properties"]["priority"];
    assert_eq!(priority["type"], json!("integer"));
    assert_eq!(priority["minimum"], json!(0));
    assert_eq!(priority["maximum"], json!(1_000_000));
    let description = fields["outcomes"]["items"]["properties"]["after_verification"]
        ["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("normal completion"));
    assert!(description.contains("plan_outcome_verification_order"));
    assert!(description.contains("plan_outcome_verification_pending"));
    let statement = fields["outcomes"]["items"]["properties"]["statement"]["description"]
        .as_str()
        .unwrap();
    assert!(statement.contains("before runtime verification"));
    assert!(statement.contains("plan_outcome_dropped"));
    assert!(fields["verification_outcomes_by_command"]["description"]
        .as_str()
        .unwrap()
        .contains("retain their original bindings"));
    let example = &tool["inputSchema"]["examples"][0];
    assert!(validate(&tool["inputSchema"], example).is_ok());
    assert!(plan_description.contains("Always include plan.verification"));
    let mut missing = example.clone();
    missing["plan"]
        .as_object_mut()
        .unwrap()
        .remove("verification");
    assert!(matches!(
        validate(&tool["inputSchema"], &missing),
        Err(Error::InvalidField { field, reason: "missing_required_field" })
            if field == "arguments.plan.verification"
    ));
    missing["plan"]["verification"] = Value::Null;
    assert!(matches!(
        validate(&tool["inputSchema"], &missing),
        Err(Error::InvalidField { field, reason: "wrong_type" })
            if field == "arguments.plan.verification"
    ));
    let mut proposal = example.clone();
    proposal["plan"]["execution_mode"] = json!("fast");
    proposal["plan"]["runtime_fusion"] = json!(false);
    proposal["plan"]["max_parallel_workers"] = json!(1);
    proposal["plan"]["review_policy"] = json!({"intermediate":true});
    proposal["plan"]["tasks"][0]["priority"] = json!(0);
    assert!(validate(&tool["inputSchema"], &proposal).is_ok());
    proposal["plan"]["execution_mode"] = json!("direct");
    assert!(validate(&tool["inputSchema"], &proposal).is_err());
    let plan = &example["plan"];
    for outcome in plan["outcomes"].as_array().unwrap() {
        assert!(
            plan["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|task| task["delivers"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&outcome["id"]))),
            "example outcome {} is not delivered",
            outcome["id"]
        );
    }
    let outcomes = &tool["inputSchema"]["properties"]["plan"]["properties"]["outcomes"];
    assert!(outcomes["description"]
        .as_str()
        .unwrap()
        .contains("Each outcome is delivered by at least one task"));
    let delivers = plan["tasks"][0]["delivers"].clone();
    assert!(delivers.is_array());
    let property = &tool["inputSchema"]["properties"]["plan"]["properties"]["tasks"]["items"]
        ["properties"]["delivers"]["description"];
    assert!(property
        .as_str()
        .unwrap()
        .contains("Every outcome of the plan must be named by at least one task here"));
}

#[test]
fn worker_tools_explain_cross_call_artifacts_and_wait_request_keys() {
    let tools = catalogue("worker", Some("worker-general"), Some("execution")).unwrap();
    for name in ["command_run", "outside_command"] {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        let description = tool["description"].as_str().unwrap();
        assert!(description.contains("TMPDIR and CORTEX_COMMAND_TMPDIR"));
        assert!(description.contains("removed when the command ends"));
        assert!(description.contains("authorized path in the current checkout"));
        assert!(description.contains("project_read"));
        if name == "outside_command" {
            assert!(tool["inputSchema"]["properties"]["cwd"]["description"]
                .as_str()
                .unwrap()
                .contains("Omit cwd to use the assigned checkout"));
        }
    }
    let wait = tools.iter().find(|t| t["name"] == "command_wait").unwrap();
    let key = wait["inputSchema"]["properties"]["request_key"]["description"]
        .as_str()
        .unwrap();
    assert!(key.contains("fresh request_key") && key.contains("Copy only tool_call_ref"));
    assert!(key.contains("retrying the identical wait"));
}

#[test]
fn release_verification_does_not_depend_on_the_handoff_stage() {
    let has = |stage: Option<&str>, name: &str| {
        catalogue("coordinator", None, stage)
            .unwrap()
            .iter()
            .any(|t| t["name"] == name)
    };
    // Handoff off: ordinary coordinator stages keep release verification and
    // never advertise the handoff tool.
    for stage in [None, Some("planning")] {
        assert!(has(stage, "release_verification_set"), "{stage:?}");
        assert!(!has(stage, "handoff_retry"), "{stage:?}");
    }
    // Handoff on: the narrowed handoff prompt offers the handoff tool only.
    assert!(has(Some("handoff"), "handoff_retry"));
    assert!(!has(Some("handoff"), "release_verification_set"));
}

#[test]
fn live_steering_advertises_targeted_changes_without_promising_replan_fallback() {
    let tools = catalogue("coordinator", None, Some("active_steering")).unwrap();
    let tool = tools.iter().find(|t| t["name"] == "steer_plan").unwrap();
    let schema = &tool["inputSchema"];
    let limit_only = json!({"source_request":"owner-message","request_key":"workers",
        "expected_plan":"a".repeat(64),"changes":{"max_parallel_workers":1}});
    assert!(validate(schema, &limit_only).is_ok());
    let mut invalid_limit = limit_only;
    invalid_limit["changes"]["max_parallel_workers"] = json!(0);
    assert!(validate(schema, &invalid_limit).is_err());
    let mut args = json!({"source_request":"owner-message","request_key":"amendment",
        "expected_plan":"a".repeat(64), "changes":{"cancel_tasks":["obsolete"],
            "add_outcomes":[{"id":"followup","statement":"Do the owner-requested follow-up."}]}});
    assert!(validate(schema, &args).is_ok());
    args["changes"]["upsert_tasks"] = json!([{"id":"followup","role":"general",
        "objective":"Add a regression test.","dependencies":["finished"],"scope":["tests"],
        "competencies":["testing"],"delivers":["followup"]}]);
    assert!(
        validate(schema, &args).is_ok(),
        "targeted changes may omit routing"
    );
    // The targeted item schema is closed and never exposes routing fields, so
    // each one the runtime refuses is also rejected before the call is sent.
    let item = &schema["properties"]["changes"]["properties"]["upsert_tasks"]["items"];
    args["changes"]["upsert_tasks"][0]["priority"] = json!(1_000_000);
    assert!(validate(schema, &args).is_ok());
    assert_eq!(
        item["properties"]["priority"],
        schema["properties"]["plan"]["properties"]["tasks"]["items"]["properties"]["priority"]
    );
    assert_eq!(item["additionalProperties"], false);
    for field in [
        "complexity",
        "work_kind",
        "provider",
        "model",
        "model_reason",
    ] {
        assert!(
            item["properties"].get(field).is_none(),
            "{field} advertised"
        );
        assert!(
            !item["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f == field),
            "{field} required"
        );
        let mut routed = args.clone();
        routed["changes"]["upsert_tasks"][0][field] = json!("high");
        assert!(validate(schema, &routed).is_err(), "{field} accepted");
    }
    // The documented example validates as written.
    assert!(validate(schema, &tool["inputSchema"]["examples"][0]).is_ok());
    args["changes"]["add_outcomes"][0] = json!({"id":"followup"});
    assert!(validate(schema, &args).is_err());
    args["changes"] = json!({});
    assert!(validate(schema, &args).is_err());
    args["changes"] = json!({"verification":[["cargo","test"]]});
    assert!(validate(schema, &args).is_err());
    args["changes"] = json!({"cancel_tasks":["obsolete"]});
    args["plan"] = json!({});
    assert!(validate(schema, &args).is_err());
    let plan_schema = &schema["properties"]["plan"];
    assert_eq!(
        plan_schema["properties"]["verification_requires_outcomes"]["type"],
        "array"
    );
    let mut full_plan = json!({"source_request":"owner-message","request_key":"full",
        "expected_plan":"a".repeat(64), "plan":{
            "tasks":[{"id":"prepare","role":"general","objective":"Prepare",
                "dependencies":[],"scope":["src"],"model":"auto","delivers":["prepare"]}],
            "verification":[["cargo","test"]], "verification_requires_outcomes":["prepare"],
            "outcomes":[{"id":"prepare","statement":"Prepare"}]}});
    assert!(validate(schema, &full_plan).is_ok());
    full_plan["plan"]["verification_requires_outcomes"] = json!([1]);
    assert!(validate(schema, &full_plan).is_err());
    let outcomes = &schema["properties"]["plan"]["properties"]["outcomes"]["description"];
    assert!(outcomes
        .as_str()
        .unwrap()
        .contains("repeating a refused amendment does not apply it"));
}

#[test]
fn shared_file_coordination_advertises_exact_execution_worker_actions() {
    let catalogue_for = |stage| catalogue("worker", Some("worker-general"), stage).unwrap();
    let execution = catalogue_for(Some("execution"));
    let tool = execution
        .iter()
        .find(|t| t["name"] == "shared_file_coordination")
        .unwrap();
    let schema = &tool["inputSchema"];
    assert!(validate(schema, &json!({"action":"inbox"})).is_ok());
    assert!(validate(
        schema,
        &json!({"action":"inbox","before_exchange_id":"some-id"})
    )
    .is_ok());
    assert!(validate(
        schema,
        &json!({"action":"respond","request_key":"ref","exchange_id":"id","response":"changing"})
    )
    .is_ok());
    assert!(validate(
        schema,
        &json!({"action":"respond","request_key":"ref","exchange_id":"id","response":"api key"})
    )
    .is_err());
    assert!(validate(schema, &json!({"action":"inbox","path":"scripts/check.sh"})).is_err());
    assert!(validate(schema, &json!({"action":"propose_edit","path":"scripts/check.sh","edit":"Add the new check to this file.","request_key":"ref"})).is_ok());
    assert!(validate(
        schema,
        &json!({"action":"proposals","before_proposal_id":"some-id"})
    )
    .is_ok());
    assert!(validate(
        schema,
        &json!({"action":"take_responsibility","proposal_id":"id","request_key":"ref"})
    )
    .is_ok());
    assert!(validate(schema, &json!({"action":"propose_edit","path":"scripts/check.sh","edit":"Fix it","request_key":"ref","peer_task_id":"untrusted"})).is_err());
    let coordinator = catalogue("coordinator", None, None).unwrap();
    let reader = coordinator
        .iter()
        .find(|t| t["name"] == "shared_file_coordination")
        .unwrap();
    assert!(validate(&reader["inputSchema"], &json!({"action":"proposals"})).is_ok());
    assert!(validate(
        &reader["inputSchema"],
        &json!({"action":"take_responsibility","proposal_id":"id","request_key":"ref"})
    )
    .is_err());
    assert!(validate(
        schema,
        &json!({"action":"ask","request_key":"ref","path":"scripts/check.sh"})
    )
    .is_err());
    assert!(!catalogue_for(Some("review"))
        .iter()
        .any(|t| t["name"] == "shared_file_coordination"));
}

pub fn validate(schema: &Value, v: &Value) -> Result<()> {
    fn valid(
        s: &Value,
        v: &Value,
        depth: usize,
        path: &mut String,
    ) -> std::result::Result<(), &'static str> {
        if depth > 64 {
            return Err("depth_limit");
        }
        if let Some(t) = s.get("type") {
            let matches_type = |t: &Value| match t.as_str() {
                Some("object") => v.is_object(),
                Some("array") => v.is_array(),
                Some("string") => v.is_string(),
                Some("integer") => v.as_i64().is_some() || v.as_u64().is_some(),
                Some("number") => v.is_number(),
                Some("boolean") => v.is_boolean(),
                Some("null") => v.is_null(),
                _ => false,
            };
            let ok = t
                .as_array()
                .map_or_else(|| matches_type(t), |types| types.iter().any(matches_type));
            if !ok {
                return Err("wrong_type");
            }
        }
        if let Some(expected) = s.get("const") {
            if expected != v {
                return Err("invalid_const");
            }
        }
        if let Some(a) = s["enum"].as_array() {
            if !a.contains(v) {
                return Err("invalid_enum");
            }
        }
        if let Some(a) = s["allOf"].as_array() {
            for subschema in a {
                valid(subschema, v, depth + 1, path)?;
            }
        }
        if let Some(a) = s["anyOf"].as_array() {
            if !a
                .iter()
                .any(|s| valid(s, v, depth + 1, &mut path.clone()).is_ok())
            {
                return Err("no_matching_alternative");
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
            if let Some(branch) = branch {
                valid(branch, v, depth + 1, path)?;
            }
        }
        if let Some(text) = v.as_str() {
            let len = text.chars().count() as u64;
            if s["minLength"].as_u64().is_some_and(|n| len < n)
                || s["maxLength"].as_u64().is_some_and(|n| len > n)
            {
                return Err("string_length");
            }
            if let Some(pattern) = s["pattern"].as_str() {
                if !regex::Regex::new(pattern).is_ok_and(|r| r.is_match(text)) {
                    return Err("invalid_pattern");
                }
            }
        }
        if let Some(n) = v.as_f64() {
            if s["minimum"].as_f64().is_some_and(|min| n < min)
                || s["maximum"].as_f64().is_some_and(|max| n > max)
            {
                return Err("number_out_of_bounds");
            }
        }
        if let Some(obj) = v.as_object() {
            if let Some(missing) = s["required"].as_array().and_then(|keys| {
                keys.iter()
                    .filter_map(Value::as_str)
                    .find(|k| !obj.contains_key(*k))
            }) {
                path.push_str(&format!(".{missing}"));
                return Err("missing_required_field");
            }
            for (k, v) in obj {
                if let Some(prop) = s["properties"].get(k) {
                    let end = path.len();
                    path.push_str(&format!(".{k}"));
                    valid(prop, v, depth + 1, path)?;
                    path.truncate(end);
                } else if s["additionalProperties"] == false {
                    // Bound caller-controlled names and quote ambiguous path segments.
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
                        path.push_str(&format!("[{}", json!(name)));
                        if truncated {
                            path.push_str("...");
                        }
                        path.push(']');
                    }
                    return Err("unexpected_property");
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
            for (i, v) in a.iter().enumerate() {
                if s["uniqueItems"] == true && a[..i].contains(v) {
                    return Err("duplicate_item");
                }
                if let Some(item) = s.get("items") {
                    let end = path.len();
                    path.push_str(&format!("[{i}]"));
                    valid(item, v, depth + 1, path)?;
                    path.truncate(end);
                }
            }
        }
        Ok(())
    }
    let mut path = String::from("arguments");
    valid(schema, v, 0, &mut path).map_err(|reason| Error::InvalidField {
        field: path,
        reason,
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_verification_guides_real_checks_and_explicit_empty_answer_checks() {
        let tools = catalogue("coordinator", None, None).unwrap();
        let plan = tools.iter().find(|t| t["name"] == "plan_submit").unwrap();
        let verification = &plan["inputSchema"]["properties"]["plan"]["properties"]["verification"];
        assert!(plan["description"]
            .as_str()
            .unwrap()
            .contains("Always include plan.verification. Send [] for deliverable=answer"));
        assert!(verification["title"]
            .as_str()
            .unwrap()
            .starts_with("[] for answer"));
        let check = verification["items"]["description"].as_str().unwrap();
        for guidance in [
            "[\"test\",\"-f\"",
            "[\"grep\",\"-q\"",
            "wc, ls, cat",
            "separate argv entries",
        ] {
            assert!(check.contains(guidance), "{guidance}");
        }
        assert!(verification["items"]["items"]["description"]
            .as_str()
            .unwrap()
            .contains("No shell operator tokens, backticks or command substitution"));
    }

    #[test]
    fn tool_discovery_advertises_listing_before_named_lookup_on_restricted_channels() {
        let tools = catalogue("coordinator", None, Some("peer_coordination")).unwrap();
        assert!(!tools.iter().any(|t| t["name"] == "project_read"));
        let discover = tools
            .iter()
            .find(|t| t["name"] == "tools_discover")
            .unwrap();
        let schema = &discover["inputSchema"];
        assert_eq!(schema["examples"][0], json!({}));
        validate(schema, &schema["examples"][0]).unwrap();
        assert!(schema["properties"]["name"]["description"]
            .as_str()
            .unwrap()
            .contains("Exact bare name already listed on this channel"));
    }

    #[test]
    fn plan_missing_piece_requires_explicit_answer_deliverable() {
        let tools = catalogue("coordinator", None, None).unwrap();
        let tool = tools.iter().find(|t| t["name"] == "plan_submit").unwrap();
        let schema = &tool["inputSchema"];
        let mut args = schema["examples"][0].clone();
        assert!(validate(schema, &args).is_ok());
        args["plan"]["missing_piece"] = json!("gap");
        for deliverable in [None, Some("changes")] {
            if let Some(value) = deliverable {
                args["plan"]["deliverable"] = json!(value);
            }
            assert!(matches!(
                validate(schema, &args),
                Err(Error::InvalidField { field, .. }) if field == "arguments.plan.deliverable"
            ));
        }
        args["plan"]["deliverable"] = json!("answer");
        args["plan"]["verification"] = json!([]);
        assert!(validate(schema, &args).is_ok());
        args["plan"]["missing_piece"] = json!(" \n\t");
        assert!(matches!(
            validate(schema, &args),
            Err(Error::InvalidField { field, reason: "invalid_pattern" })
                if field == "arguments.plan.missing_piece"
        ));
    }

    #[test]
    fn report_discovery_distinguishes_direct_pages_from_optional_batch_members() {
        for (role, profile, stage) in [
            ("coordinator", None, None),
            ("worker", Some("worker-general"), Some("execution")),
            ("worker", Some("worker-code-reviewer"), Some("review")),
        ] {
            let tools = catalogue(role, profile, stage).unwrap();
            let report = tools.iter().find(|t| t["name"] == "read_report").unwrap();
            let output = &report["outputSchema"];
            assert_eq!(output["additionalProperties"], false);
            assert_eq!(output["properties"]["command_citations"]["type"], "string");
            assert!(!output["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|key| key == "command_citations"));
            let description = report["description"].as_str().unwrap();
            let preview = description.chars().take(160).collect::<String>();
            assert!(preview.contains("direct read_report calls"));
            assert!(preview.contains("continuation pages"));
            assert!(preview.contains("Only optional reports"));
            assert!(!description.contains("When several reports or files are needed"));
            let batch = tools.iter().find(|t| t["name"] == "read_batch").unwrap();
            let branch = batch["inputSchema"]["properties"]["calls"]["items"]["allOf"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["if"]["properties"]["tool"]["enum"][0] == "read_report")
                .unwrap();
            assert_eq!(
                branch["then"]["properties"]["arguments"],
                report["inputSchema"]
            );
            assert!(branch["description"]
                .as_str()
                .unwrap()
                .contains("required report sections"));
        }
    }
    #[test]
    fn peer_discovery_and_context_advertise_distinct_required_arguments() {
        let tools = catalogue("coordinator", None, None).unwrap();
        let tool = tools
            .iter()
            .find(|t| t["name"] == "peer_coordination")
            .unwrap();
        let schema = &tool["inputSchema"];
        assert!(validate(schema, &json!({"action":"discover"})).is_ok());
        assert!(validate(schema, &json!({"action":"context","target_task_id":"peer"})).is_ok());
        assert!(validate(schema, &json!({"action":"context"})).is_err());
        assert!(schema["properties"]["action"]["description"]
            .as_str()
            .unwrap()
            .contains("requires target_task_id"));
        assert!(schema["properties"]["target_task_id"]["description"]
            .as_str()
            .unwrap()
            .contains("never your own task ID"));
    }

    #[test]
    fn command_status_contract_keeps_historical_citations_out_of_channel_handles() {
        for (role, profile, stage) in [
            ("worker", Some("worker-general"), Some("execution")),
            ("worker", Some("worker-code-reviewer"), Some("review")),
        ] {
            let tools = catalogue(role, profile, stage).unwrap();
            let tool = tools
                .iter()
                .find(|t| t["name"] == "command_status")
                .unwrap();
            assert!(validate(
                &tool["inputSchema"],
                &json!({"tool_call_ref":"native-command:current"})
            )
            .is_ok());
            assert!(tool["description"]
                .as_str()
                .unwrap()
                .contains("not a status handle for this channel"));
            assert!(
                tool["inputSchema"]["properties"]["tool_call_ref"]["description"]
                    .as_str()
                    .unwrap()
                    .contains("same task and service invocation")
            );
        }
        assert!(!catalogue("coordinator", None, None)
            .unwrap()
            .iter()
            .any(|t| t["name"] == "command_status"));
    }

    #[test]
    fn restricted_batch_guidance_matches_its_members_and_required_report_rules() {
        let tools = catalogue("coordinator", None, Some("active_steering")).unwrap();
        let batch = tools.iter().find(|t| t["name"] == "read_batch").unwrap();
        let description = batch["description"].as_str().unwrap();
        assert!(!description.contains("read_large_output"));
        let calls = &batch["inputSchema"]["properties"]["calls"];
        assert!(!calls["description"]
            .as_str()
            .unwrap()
            .contains("read_large_output"));
        assert!(!calls["items"]["properties"]["tool"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "read_large_output"));
        assert!(description.contains("direct read_report calls"));
        assert!(description.contains("original member tool directly"));
        let arguments = calls["items"]["properties"]["arguments"]["description"]
            .as_str()
            .unwrap();
        assert!(arguments.starts_with("Use direct read_report calls for required reports"));
        assert!(arguments.contains("continuation pages"));
        assert!(arguments.contains("inputSchema.properties.calls.items.allOf"));
        let report = batch["inputSchema"]["properties"]["calls"]["items"]["allOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["if"]["properties"]["tool"]["enum"][0] == "read_report")
            .unwrap();
        assert!(report["description"]
            .as_str()
            .unwrap()
            .contains("continuation pages"));
    }

    #[test]
    fn project_reads_do_not_supply_command_references() {
        let tools = catalogue("worker", Some("worker-general"), Some("execution")).unwrap();
        let submit = tools.iter().find(|t| t["name"] == "result_submit").unwrap();
        let schema = &submit["inputSchema"];
        let mut args = json!({
            "request_key":"submit", "objective_status":"complete", "summary":"Read the file.",
            "report":"## Evidence\nRead the file with project_read.",
            "checks":[{"name":"read","outcome":"passed","expected_exit_code":0,"tool_call_ref":""}]
        });
        assert!(matches!(
            validate(schema, &args),
            Err(Error::InvalidField {field, reason:"string_length"})
                if field == "arguments.checks[0].tool_call_ref"
        ));
        args["checks"] = json!([]);
        validate(schema, &args).unwrap();
    }

    #[test]
    fn result_check_argv_accepts_the_execution_argument_bound_without_requiring_it() {
        let tools = catalogue("worker", Some("worker-backend-dev"), Some("execution")).unwrap();
        let submit = tools.iter().find(|t| t["name"] == "result_submit").unwrap();
        let schema = &submit["inputSchema"];
        let mut args = json!({
            "request_key":"submit", "objective_status":"complete", "summary":"Checked",
            "report":"## Evidence",
            "checks":[{"name":"tests","outcome":"passed","tool_call_ref":"native-command:kept"}]
        });
        assert!(validate(schema, &args).is_ok());
        args["checks"][0]["command"] = json!(["tool", "x".repeat(16_384)]);
        assert!(validate(schema, &args).is_ok());
        args["checks"][0]["command"][1] = json!("x".repeat(16_385));
        assert!(matches!(
            validate(schema, &args),
            Err(Error::InvalidField { field, reason: "string_length" })
                if field == "arguments.checks[0].command[1]"
        ));
    }

    #[test]
    fn result_submit_language_guidance_preserves_literal_evidence() {
        for (profile, stage) in [
            ("worker-general", "execution"),
            ("worker-code-reviewer", "review"),
            ("worker-senior-consultant", "execution"),
        ] {
            let tools = catalogue("worker", Some(profile), Some(stage)).unwrap();
            let result = tools.iter().find(|t| t["name"] == "result_submit").unwrap();
            let description = result["description"].as_str().unwrap();
            assert!(description.contains("in English regardless of the chat language"));
            assert!(description.contains("Preserve exact quotations"));
            let fields = &result["inputSchema"]["properties"];
            let checks = &fields["checks"]["items"]["properties"];
            let english = |field: &Value| {
                field["description"]
                    .as_str()
                    .is_some_and(|s| s.contains("Write prose in English"))
            };
            for field in [
                &fields["summary"],
                &fields["report"],
                &fields["report_title"],
                &fields["blocker"]["properties"]["detail"],
                &checks["name"],
                &checks["blocker"],
            ] {
                assert!(english(field), "{profile} {field}");
            }
            assert_eq!(
                english(&checks["probe_withdrawn"]),
                checks["tool_call_ref"].is_object()
            );
            assert!(!english(&checks["tool_call_ref"]));
            if stage == "review" {
                let gaps = &fields["not_covered"]["items"]["properties"];
                assert!(english(&gaps["item"]));
                assert!(english(&gaps["reason"]));
                assert!(!english(&gaps["blocker"]));
                assert!(english(&fields["findings"]["items"]["properties"]["fix"]));
                assert!(english(
                    &fields["goal_coverage"]["items"]["properties"]["note"]
                ));
                assert!(fields.get("remaining").is_none());
            } else {
                assert!(english(&fields["remaining"]["items"]));
                assert!(fields.get("goal_coverage").is_none());
            }
        }
    }

    #[test]
    fn submission_guidance_matches_the_resolved_channel() {
        for (profile, stage) in [
            ("worker-general", "execution"),
            ("worker-code-reviewer", "review"),
            ("worker-senior-consultant", "execution"),
        ] {
            let tools = catalogue("worker", Some(profile), Some(stage)).unwrap();
            let result = tools.iter().find(|t| t["name"] == "result_submit").unwrap();
            let description = result["description"].as_str().unwrap();
            for field in result["inputSchema"]["required"].as_array().unwrap() {
                assert!(
                    description.contains(field.as_str().unwrap()),
                    "{profile} {field}"
                );
            }
            assert!(description.contains("report.sections"));
            let checks = &result["inputSchema"]["properties"]["checks"]["items"]["properties"];
            assert_eq!(
                result["inputSchema"]["properties"]["checks"]["title"]
                    .as_str()
                    .is_some_and(|title| title.contains("passed/failed require")),
                checks["tool_call_ref"].is_object()
            );
            assert_eq!(
                description.contains("command_run"),
                checks["tool_call_ref"].is_object()
            );
            assert_eq!(
                description.contains("outside_command"),
                checks["tool_call_ref"].is_object()
            );
            if stage == "review" {
                assert!(!description.contains("objective_status"));
                assert!(description.contains("item, reason and blocker"));
                assert!(description.contains("node, files, fix and cross_cutting"));
                assert!(description.contains("coverage_cursor"));
            } else {
                assert!(!description.contains("goal_coverage"));
                assert!(description.contains("assignment_outcome=failed"));
            }
            let report = tools.iter().find(|t| t["name"] == "write_report").unwrap();
            let description = report["description"].as_str().unwrap();
            assert!(description.contains("result_submit with a distinct request_key"));
            for field in report["inputSchema"]["required"].as_array().unwrap() {
                assert!(
                    description.contains(field.as_str().unwrap()),
                    "{profile} {field}"
                );
            }
        }
        let tools = catalogue("coordinator", None, None).unwrap();
        let description = |name: &str| {
            tools.iter().find(|t| t["name"] == name).unwrap()["description"]
                .as_str()
                .unwrap()
        };
        assert!(!description("write_report").contains("result_submit"));
        assert!(description("plan_submit").contains("read_batches"));
        assert!(description("project_read").contains("Omit metadata_only"));
    }
    /// Every model-authored owner question advertises its owner-decision declaration
    /// (`owner_decision_kind`, `why_only_owner`), alone and in a batch.
    #[test]
    fn owner_questions_advertise_the_owner_decision_declaration() {
        let declared = json!({"question":"Which tier first?","options":["Monthly","Yearly"],"recommended":2,
            "request_key":"tier","owner_decision_kind":"product_choice","why_only_owner":"A product choice."});
        let batch = json!({"request_key":"batch","questions":[{"question":"Which tier first?",
            "options":["Monthly","Yearly"],"recommended":2,"owner_decision_kind":"spending",
            "why_only_owner":"It costs money."},{"question":"Which logo colour?",
            "options":["Blue","Green"],"recommended":1,"owner_decision_kind":"product_choice",
            "why_only_owner":"A creative choice."}]});
        for (role, profile, stage, name) in [
            ("coordinator", None, None, "user_question_request"),
            (
                "coordinator",
                None,
                Some("owner_decision"),
                "user_question_request",
            ),
            (
                "worker",
                Some("worker-general"),
                Some("execution"),
                "ask_question",
            ),
        ] {
            let tools = catalogue(role, profile, stage).unwrap();
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            let kinds = &tool["inputSchema"]["properties"]["owner_decision_kind"]["enum"];
            assert_eq!(kinds.as_array().map(Vec::len), Some(6), "{role} {stage:?}");
            validate(&tool["inputSchema"], &declared).unwrap();
            if stage != Some("owner_decision") {
                validate(&tool["inputSchema"], &batch).unwrap();
            }
            let invalid = json!({"question":"Which tier first?","options":["Monthly","Yearly"],
                "recommended":2,"request_key":"tier","owner_decision_kind":"process"});
            assert!(validate(&tool["inputSchema"], &invalid).is_err());
        }
    }
    use serde_json::json;
    #[test]
    fn result_blocker_requires_exact_tool_capability() {
        let tools = catalogue("worker", Some("worker-general"), Some("execution")).unwrap();
        let schema = &tools.iter().find(|t| t["name"] == "result_submit").unwrap()["inputSchema"];
        let mut args = json!({"request_key":"blocked","report":"Fixture","summary":"Fixture","checks":[],
            "assignment_outcome":"failed","objective_status":"partial","remaining":["Inspect the image"],
            "blocker":{"kind":"tool_unavailable","detail":"The required tool was not advertised."}});
        let blocker = &schema["properties"]["blocker"];
        assert!(validate(schema, &args).is_err());
        assert!(validate(blocker, &args["blocker"]).is_err());
        args["blocker"]["capability"] = json!(" ");
        assert!(validate(blocker, &args["blocker"]).is_err());
        args["blocker"]["capability"] = json!("project_read image rendering");
        assert!(validate(blocker, &args["blocker"]).is_ok());
        assert!(
            validate(schema, &args).is_ok(),
            "{:?}",
            validate(schema, &args)
        );
        assert!(validate(
            blocker,
            &json!({"kind":"missing_access","detail":"The read was refused."})
        )
        .is_ok());
    }

    #[test]
    fn retained_output_scope_is_advertised_to_report_readers() {
        for (role, profile) in [
            ("coordinator", None),
            ("worker", Some("worker-senior-consultant")),
        ] {
            let tools = catalogue(role, profile, Some("execution")).unwrap();
            let tool = tools
                .iter()
                .find(|t| t["name"] == "read_large_output")
                .unwrap();
            let description = tool["description"].as_str().unwrap();
            assert!(description.contains("authorized output scope"));
            assert!(description.contains("citation in a published report"));
            assert!(description.contains("read_report"));
        }
    }
    #[test]
    fn exact_scope_question_is_distinct_from_free_form_questions() {
        let tools = catalogue("coordinator", None, None).unwrap();
        let tool = tools
            .iter()
            .find(|t| t["name"] == "user_question_request")
            .unwrap();
        let schema = &tool["inputSchema"];
        let mut args = json!({"request_key":"scope","scope_reduction":{
            "source_request":"owner","exclude_outcomes":["optional"]}});
        assert!(validate(schema, &args).is_ok());
        args["question"] = json!("Mislabel the owner action");
        assert!(validate(schema, &args).is_err());
        assert!(validate(
            schema,
            &json!({"request_key":"normal","question":"Which option?",
            "options":["First","Second"],"recommended":1})
        )
        .is_ok());
    }

    #[test]
    fn recovery_skill_starts_with_an_offered_stage_tool() {
        let skill = include_str!("../../../skills/context-compaction/SKILL.md");
        for (role, profile, stage, tool) in [
            ("coordinator", None, Some("active_steering"), "read_capsule"),
            ("coordinator", None, Some("owner_decision"), "read_capsule"),
            ("coordinator", None, Some("handoff"), "read_capsule"),
            ("coordinator", None, None, "task_get_context"),
            (
                "worker",
                Some("worker-general"),
                Some("execution"),
                "read_capsule",
            ),
            (
                "worker",
                Some("worker-code-reviewer"),
                Some("review"),
                "read_capsule",
            ),
        ] {
            assert!(skill.contains(&format!("`{tool}`")));
            assert!(
                catalogue(role, profile, stage)
                    .unwrap()
                    .iter()
                    .any(|entry| entry["name"] == tool),
                "{role} {stage:?} does not offer {tool}"
            );
        }
        let active = skill
            .split("## Coordinator on an active steering turn")
            .nth(1)
            .unwrap()
            .split("## Coordinator on other turns")
            .next()
            .unwrap();
        assert!(active.contains("`read_capsule`"));
        assert!(!active.contains("`task_get_context`"));
    }

    #[test]
    fn stop_worker_requires_exact_identity_and_live_coordinator_stage() {
        for (role, profile, stage, offered) in [
            ("coordinator", None, Some("active_steering"), true),
            ("coordinator", None, None, false),
            ("coordinator", None, Some("handoff"), false),
            ("worker", Some("worker-general"), Some("execution"), false),
        ] {
            let tools = catalogue(role, profile, stage).unwrap();
            let tool = tools
                .iter()
                .find(|tool| tool["name"] == "steer_worker_stop");
            assert_eq!(tool.is_some(), offered);
            if let Some(tool) = tool {
                let schema = &tool["inputSchema"];
                let mut args = json!({"source_request":"owner","request_key":"stop","node":"work",
                    "assignment_ref":"assignment","attempt":"attempt","reason":"Change plan."});
                assert!(validate(schema, &args).is_ok());
                args.as_object_mut().unwrap().remove("attempt");
                assert!(validate(schema, &args).is_err());
            }
        }
        assert!(!active_steering_read("steer_worker_stop"));
    }

    #[test]
    fn task_proposals_are_owner_effects_for_coordinators_and_execution_workers_only() {
        let names = [
            "workspace_task_create_propose",
            "workspace_task_edit_propose",
        ];
        for (role, profile, stage, offered) in [
            ("coordinator", None, None, true),
            ("worker", Some("worker-general"), Some("execution"), true),
            (
                "worker",
                Some("worker-code-reviewer"),
                Some("review"),
                false,
            ),
            ("coordinator", None, Some("active_steering"), false),
            ("coordinator", None, Some("owner_decision"), false),
        ] {
            let tools = catalogue(role, profile, stage).unwrap();
            for name in names {
                let tool = tools.iter().find(|tool| tool["name"] == name);
                assert_eq!(tool.is_some(), offered, "{role}/{stage:?}/{name}");
                if let Some(tool) = tool {
                    assert_eq!(tool["annotations"]["readOnlyHint"], false);
                }
                assert!(!active_steering_read(name));
            }
        }
        let [create, edit] = workspace_task_proposals();
        let attachment = json!({"name":"brief.txt","mimeType":"text/plain","data":"aGk="});
        assert!(validate(&create["inputSchema"], &json!({"request_key":"a","title":"New","description":"Task","sprint_id":"sp","attachments":[attachment.clone()]})).is_ok());
        assert!(validate(
            &create["inputSchema"],
            &json!({"request_key":"a","title":"New","description":"Task","approved":true})
        )
        .is_err());
        assert!(validate(&edit["inputSchema"], &json!({"request_key":"a","task_id":"wt","expected_version":"2","title":"New","attachments":[attachment]})).is_ok());
        assert!(validate(
            &edit["inputSchema"],
            &json!({"request_key":"a","task_id":"wt","expected_version":"2"})
        )
        .is_err());
        assert!(validate(&edit["inputSchema"], &json!({"request_key":"a","task_id":"wt","expected_version":"2","description":"New","sprint_id":"sp"})).is_err());
    }
    #[test]
    fn schema_examples_and_nested_edit_failures_match_the_advertised_contract() {
        for tool in snapshot()["tools"].as_object().unwrap().values() {
            if let Some(examples) = tool["inputSchema"]["examples"].as_array() {
                for args in examples {
                    validate(&tool["inputSchema"], args).unwrap();
                }
            }
        }
        let schema = snapshot()["tools"]
            .as_object()
            .unwrap()
            .values()
            .find(|t| t["name"] == "project_edit")
            .unwrap()["inputSchema"]
            .clone();
        let args = json!({"path":"fixture","edits":[{"old_string":"x","new_string":""},{"old_string":"y"}]});
        assert!(
            matches!(validate(&schema,&args),Err(Error::InvalidField{field,reason:"missing_required_field"}) if field=="arguments.edits[1].new_string")
        );
    }
    #[test]
    fn question_option_details_accept_legacy_and_detailed_choices() {
        for (role, profile, name) in [
            ("coordinator", None, "user_question_request"),
            ("worker", Some("worker-backend-dev"), "ask_question"),
        ] {
            let tool = catalogue(role, profile, Some("execution"))
                .unwrap()
                .into_iter()
                .find(|t| t["name"] == name)
                .unwrap();
            for batch in [false, true] {
                let args = |option: Value| {
                    let q = json!({"question":"Use this route?", "options":[option, "No"], "recommended":2});
                    if batch {
                        json!({"request_key":"q", "questions":[q, {"question":"Continue?", "options":["Yes","No"], "recommended":1}]})
                    } else {
                        let mut q = q;
                        q["request_key"] = json!("q");
                        q
                    }
                };
                let schema = &tool["inputSchema"];
                assert!(validate(schema, &args(json!("Yes"))).is_ok());
                let mut question = args(json!("Yes"));
                let member = if batch {
                    &mut question["questions"][0]
                } else {
                    &mut question
                };
                member.as_object_mut().unwrap().remove("recommended");
                assert!(validate(schema, &question).is_err());
                for invalid in [json!(0), json!(9), json!("1"), json!([1, 2])] {
                    let mut question = args(json!("Yes"));
                    let member = if batch {
                        &mut question["questions"][0]
                    } else {
                        &mut question
                    };
                    member["recommended"] = invalid;
                    assert!(validate(schema, &question).is_err());
                }
                assert!(validate(schema, &args(json!({"label":"Yes"}))).is_ok());
                assert!(validate(
                    schema,
                    &args(json!({"label":"Yes", "detail":"я".repeat(1000)}))
                )
                .is_ok());
                for long_choice in [
                    json!("A".repeat(1001)),
                    json!({"label":"A".repeat(1001)}),
                    json!({"label":"Yes","detail":"я".repeat(1001)}),
                ] {
                    assert!(validate(schema, &args(long_choice)).is_ok());
                }
                for invalid in [
                    json!({"label":"Yes","detail":""}),
                    json!({"label":"Yes","detail":null}),
                    json!({"detail":"Missing label"}),
                    json!({"label":"Yes","extra":"no"}),
                ] {
                    assert!(
                        validate(schema, &args(invalid.clone())).is_err(),
                        "{name}: {invalid}"
                    );
                }
            }
        }
    }
    #[test]
    fn nullable_output_types_still_check_their_other_constraints() {
        let schema = json!({"type":["string","null"],"pattern":"^r_[0-9a-f]{12}$"});
        assert!(validate(&schema, &Value::Null).is_ok());
        assert!(validate(&schema, &json!("r_0123456789ab")).is_ok());
        assert!(validate(&schema, &json!("bad")).is_err());
        assert!(validate(&schema, &json!(false)).is_err());
        assert!(validate(&json!({"type":[]}), &Value::Null).is_err());
    }

    #[test]
    fn validates_const_and_all_of_with_specific_diagnostics() {
        let schema = json!({
            "type":"object",
            "properties":{"kind":{"const":"send"}},
            "allOf":[
                {"required":["kind"]},
                {"if":{"properties":{"kind":{"const":"send"}}},
                 "then":{"required":["request_key"]}}
            ]
        });
        assert!(validate(&schema, &json!({"kind":"send","request_key":"k"})).is_ok());
        assert!(matches!(
            validate(&schema, &json!({"kind":"send"})),
            Err(Error::InvalidField { field, reason: "missing_required_field" })
                if field == "arguments.request_key"
        ));
        assert!(matches!(
            validate(&json!({"const":"send"}), &json!("reply")),
            Err(Error::InvalidField { field, reason: "invalid_const" })
                if field == "arguments"
        ));
    }

    #[test]
    fn peer_action_conditions_use_const_to_select_only_matching_then_branch() {
        let tool = catalogue("coordinator", None, None)
            .unwrap()
            .into_iter()
            .find(|tool| tool["name"] == "peer_coordination")
            .unwrap();
        let schema = &tool["inputSchema"];
        assert!(validate(schema, &json!({"action":"discover"})).is_ok());
        assert!(validate(
            schema,
            &json!({"action":"context","target_task_id":"task-2"})
        )
        .is_ok());
        assert!(matches!(
            validate(schema, &json!({"action":"context"})),
            Err(Error::InvalidField { field, reason: "missing_required_field" })
                if field == "arguments.target_task_id"
        ));
        assert!(matches!(
            validate(schema, &json!({"action":"send"})),
            Err(Error::InvalidField { field, reason: "missing_required_field" })
                if field == "arguments.request_key"
        ));
    }
}

#[cfg(test)]
#[test]
fn shared_conflict_tools_follow_the_dedicated_channel_contract() {
    use cortex_core::lifecycle::shared_conflict as conflict;
    let coordinator = catalogue("coordinator", None, Some(conflict::STAGE)).unwrap();
    let assign = coordinator
        .iter()
        .find(|t| t["name"] == conflict::ASSIGN)
        .unwrap();
    assert!(coordinator.iter().all(
        |t| t["name"] == conflict::ASSIGN || active_steering_read(t["name"].as_str().unwrap())
    ));
    assert!(validate(
        &assign["inputSchema"],
        &json!({
            "request_key":"resolve", "conflict_id":"conflict:example"
        })
    )
    .is_ok());
    assert!(catalogue("coordinator", None, None)
        .unwrap()
        .iter()
        .all(|t| t["name"] != conflict::ASSIGN));
    let worker = catalogue("worker", Some("worker-backend-dev"), Some("execution")).unwrap();
    let submit = worker
        .iter()
        .find(|t| t["name"] == conflict::SUBMIT)
        .unwrap();
    assert!(validate(
        &submit["inputSchema"],
        &json!({
            "request_key":"bytes", "conflict_id":"conflict:example",
            "files":[{"path":"alpha.txt","text":"resolved\n"}]
        })
    )
    .is_ok());
    assert!(validate(
        &submit["inputSchema"],
        &json!({
            "request_key":"bytes", "conflict_id":"conflict:example", "files":[]
        })
    )
    .is_err());
    let mut page = json!({"request_key":"page", "conflict_id":"conflict:example",
        "page":{"path":"alpha.txt","offset":0,"text":"resolved","complete":true}});
    assert!(validate(&submit["inputSchema"], &page).is_ok());
    page["seal"] = json!(true);
    assert!(validate(&submit["inputSchema"], &page).is_err());
    page.as_object_mut().unwrap().remove("page");
    assert!(validate(&submit["inputSchema"], &page).is_ok());
    page["seal"] = json!(false);
    assert!(validate(&submit["inputSchema"], &page).is_err());
    let reviewer = catalogue("worker", Some("worker-code-reviewer"), Some("review")).unwrap();
    assert!(reviewer
        .iter()
        .all(|t| t["name"] != conflict::READ && t["name"] != conflict::SUBMIT));
}

#[cfg(test)]
#[test]
fn recovery_strategy_selection_is_advertised_on_the_existing_scoped_tool() {
    let tools = catalogue("coordinator", None, Some("technical_recovery")).unwrap();
    let tool = tools
        .iter()
        .find(|t| t["name"] == "runtime_recovery_decide")
        .unwrap();
    let strategy = &tool["inputSchema"]["properties"]["strategy"];
    assert_eq!(
        strategy["enum"],
        json!([
            "repair",
            "targeted_repair",
            "resume_review",
            "escalate_route",
            "consult",
            "reassign"
        ])
    );
    for description in [&tool["description"], &strategy["description"]] {
        let text = description.as_str().unwrap();
        assert!(text.contains(
            "targeted_repair only when available_recovery_strategies explicitly offers it"
        ));
        assert!(text.contains("review_findings_require_coordinator or review_cycle_limit"));
        assert!(text.contains("available_recovery_strategies explicitly offers it"));
        assert!(text.contains("reuses the existing plan") && text.contains("owned findings"));
        assert!(text.contains("Independent review and mandatory checks"));
        assert!(text.contains("repair to revise remaining work in the same plan"));
    }
    let reason = tool["inputSchema"]["properties"]["reason"]["description"]
        .as_str()
        .unwrap();
    assert!(reason.contains("changed hypothesis and how to verify it"));
    for text in [reason, tool["description"].as_str().unwrap()] {
        assert!(text.contains("technical_delivery_scope omit strategy"));
        assert!(text.contains("facts.retry=true"));
        assert!(text.contains("one exact facts.references entry"));
        assert!(text.contains("at least four additional words"));
    }
    assert!(!catalogue("coordinator", None, None)
        .unwrap()
        .iter()
        .any(|t| t["name"] == "runtime_recovery_decide"));
}

#[cfg(test)]
#[test]
fn targeted_repair_uses_the_retry_decision_and_existing_reason_field() {
    let tools = catalogue("coordinator", None, Some("technical_recovery")).unwrap();
    let tool = tools
        .iter()
        .find(|t| t["name"] == "runtime_recovery_decide")
        .unwrap();
    let schema = &tool["inputSchema"];
    let reason = "The failure happens on a repeated save. Verify that two saves keep one record.";
    for strategy in ["repair", "targeted_repair"] {
        let mut args = json!({"decision":"retry","strategy":strategy,"reason":reason});
        assert!(validate(schema, &args).is_ok());
        args["reason"] = json!(" \n");
        assert!(validate(schema, &args).is_err());
    }
    for decision in ["keep_both", "preserve_separate", "ask_owner", "retry"] {
        let mut args = json!({"decision":decision,"reason":reason});
        if decision == "ask_owner" {
            args["question"] = json!({"text":"Which result should remain?",
                "options":[{"action":"keep","label":"Keep this result"}]});
        }
        assert!(validate(schema, &args).is_ok());
        args["strategy"] = json!("targeted_repair");
        assert_eq!(validate(schema, &args).is_ok(), decision == "retry");
    }
}

#[cfg(test)]
#[test]
fn peer_discovery_rules_are_visible_to_name_and_description_only_hosts() {
    for stage in [
        None,
        Some("planning"),
        Some("active_steering"),
        Some("peer_coordination"),
    ] {
        let tools = catalogue("coordinator", None, stage).unwrap();
        let tool = tools
            .iter()
            .find(|t| t["name"] == "peer_coordination")
            .unwrap();
        let visible = tool["description"].as_str().unwrap();
        assert!(visible.contains("action=discover"), "{stage:?}: {visible}");
        assert!(visible.contains("action=context"), "{stage:?}: {visible}");
        assert!(
            visible.contains("target_task_id") && visible.contains("never your own task ID"),
            "{stage:?}: {visible}"
        );
    }
}
