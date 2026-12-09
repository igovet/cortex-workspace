//! Coordinator questions and evidence-backed skill consent. No project mutations.
use super::{domain, event_tx, request_tx};
use crate::{error::refuse, CoreError, CoreResult, TaskState};
use rusqlite::{OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

fn normalized(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('ſ', "s")
}

/// The coordinator's post-verification close question is a normal question at
/// the tool boundary (it deliberately carries no owner_action).  Once the
/// runtime has a current deferred-verification record, an explicitly close-like
/// option is the typed close decision; arbitrary prose must not acquire close
/// semantics.
fn post_verification_close_form(form: &Value) -> bool {
    let Some(options) = form["options"].as_array() else {
        return false;
    };
    options
        .iter()
        .filter_map(super::waits::option_label)
        .filter(|label| {
            super::reconciliation::close_choice(&super::reconciliation::close_normalized(label))
        })
        .count()
        == 1
}
pub fn safe_options(options: &Value, action: &str) -> bool {
    let pairs = match action {
        "create" => [
            ["Create the skill", "Not now"],
            ["Создать навык", "Не сейчас"],
            ["Approve creating the skill", "Decline creating the skill"],
            ["Одобрить создание навыка", "Отклонить создание навыка"],
        ],
        "update" => [
            ["Update the skill", "Not now"],
            ["Обновить навык", "Не сейчас"],
            ["Approve updating the skill", "Decline updating the skill"],
            ["Одобрить обновление навыка", "Отклонить обновление навыка"],
        ],
        _ => return false,
    };
    options.as_array().is_some_and(|a| {
        a.len() == 2
            && pairs.iter().any(|p| {
                a.iter()
                    .zip(p)
                    .all(|(a, b)| a.as_str().is_some_and(|s| normalized(s) == normalized(b)))
            })
    })
}
pub fn decide(options: &Value, answer: &str, action: &str) -> &'static str {
    if !safe_options(options, action) {
        return "unclear";
    }
    let answer = normalized(answer);
    if answer == "1" || answer == normalized(options[0].as_str().unwrap()) {
        "approved"
    } else if answer == "2" || answer == normalized(options[1].as_str().unwrap()) {
        "declined"
    } else {
        "unclear"
    }
}
fn skill_state(root: &Path, name: &str) -> &'static str {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
    };
    let Ok(root) = CString::new(root.as_os_str().as_bytes()) else {
        return "other";
    };
    let fd = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return "other";
    }
    let mut parent = unsafe { OwnedFd::from_raw_fd(fd) };
    for part in [".agents", "skills", name, "SKILL.md"] {
        let c = CString::new(part).unwrap();
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if part == "SKILL.md" {
                libc::O_NONBLOCK
            } else {
                libc::O_DIRECTORY
            };
        let fd = unsafe { libc::openat(parent.as_raw_fd(), c.as_ptr(), flags) };
        if fd < 0 {
            return if part != "SKILL.md"
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound
            {
                "absent"
            } else {
                "other"
            };
        }
        parent = unsafe { OwnedFd::from_raw_fd(fd) };
        if part == "SKILL.md" {
            let file = std::fs::File::from(parent);
            return if file.metadata().is_ok_and(|m| m.is_file()) {
                "skill"
            } else {
                "other"
            };
        }
    }
    "other"
}
fn validate(db: &Transaction<'_>, root: &Path, task: &str, args: &Value) -> CoreResult<Value> {
    let mut p = args["skill_proposal"].clone();
    let name = p["name"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_skill_name"))?;
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return refuse("invalid_skill_name");
    }
    let action = p["action"].as_str().unwrap_or("");
    if !safe_options(&args["options"], action) {
        return refuse("skill_proposal_options");
    }
    let evidence = p["evidence"]
        .as_array()
        .ok_or(CoreError::Refused("skill_proposal_evidence"))?;
    let refs: BTreeSet<_> = evidence.iter().map(|e| e["report_id"].as_str()).collect();
    if !(2..=5).contains(&evidence.len()) || refs.len() != evidence.len() {
        return refuse("skill_proposal_evidence");
    }
    let mut snapshots = Vec::new();
    for item in evidence {
        let id = item["report_id"]
            .as_str()
            .ok_or(CoreError::Refused("skill_proposal_evidence"))?;
        let row: Option<(String,String)> = db.query_row(
            "SELECT task_id,coalesce((SELECT title FROM editions WHERE report_id=reports.id ORDER BY sequence DESC LIMIT 1),'')
             FROM reports WHERE id=? AND kind='report' AND EXISTS(SELECT 1 FROM editions WHERE report_id=reports.id)",
            [id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        let (source, title) = row.ok_or(CoreError::Refused("skill_proposal_evidence_unknown"))?;
        snapshots.push(json!({"report_id":id,"task_id":source,"title":title.chars().take(200).collect::<String>(),"case":item["case"]}));
    }
    let rows = db.prepare("SELECT task_id,payload_json FROM runtime_events WHERE type='USER_QUESTION_REQUESTED' AND json_extract(payload_json,'$.skill_proposal') IS NOT NULL")?
        .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<Result<Vec<_>,_>>()?;
    for (other, raw) in rows {
        let q: Value = serde_json::from_str(&raw)?;
        let status: Option<String> = db
            .query_row(
                "SELECT status FROM pending_questions WHERE id=?",
                [q["question_id"].as_str()],
                |r| r.get(0),
            )
            .optional()?;
        if !status
            .as_deref()
            .is_some_and(|s| s == "open" || s == "answered")
        {
            continue;
        }
        if other == task {
            return refuse("skill_proposal_limit");
        }
        if q["skill_proposal"]["name"] == name {
            if status.as_deref() == Some("open") {
                return refuse("skill_proposal_pending");
            }
            if q["skill_proposal"]["action"] == action {
                return refuse("skill_proposal_already_asked");
            }
        }
    }
    let state = skill_state(root, name);
    // Descriptor-relative inspection never follows project symlink ancestry.
    if action == "create" && state != "absent" {
        return refuse("skill_proposal_exists");
    }
    if action == "update" && state != "skill" {
        return refuse("skill_proposal_missing");
    }
    p["evidence"] = json!(snapshots);
    p["observed_skill_state"] = json!(state);
    Ok(p)
}
pub fn check_question_state(db: &rusqlite::Connection, task: &str) -> CoreResult<()> {
    let (current, _) = domain::task_tx(db, task)?;
    if !matches!(current, TaskState::Planning | TaskState::Reconciling) {
        return Err(CoreError::QuestionState { current });
    }
    Ok(())
}

pub fn request(
    db: &Transaction<'_>,
    root: &Path,
    task: &str,
    channel: &str,
    key: &str,
    args: &Value,
) -> CoreResult<Value> {
    request_tx(
        db,
        task,
        channel,
        key,
        "user_question_request",
        args,
        || {
            check_question_state(db, task)?;
            let (state, revision) = domain::task_tx(db, task)?;
            let scope = args
                .get("scope_reduction")
                .map(|request| {
                    if args.get("skill_proposal").is_some()
                        || args.get("owner_action").is_some()
                        || args.get("questions").is_some()
                    {
                        return refuse("owner_action_invalid");
                    }
                    super::scope_reduction::prepare(db, task, request)
                })
                .transpose()?;
            let scope_form = if let Some(scope) = &scope {
                let (heading, approve, decline, checks) =
                    if domain::task_language_tx(db, task)? == "ru" {
                        (
                            "Исключить эти результаты из поручения?",
                            "Подтвердить исключение",
                            "Сохранить текущий объём",
                            "Исключаемые проверки",
                        )
                    } else {
                        (
                            "Remove these outcomes from the request?",
                            "Confirm scope reduction",
                            "Keep the current scope",
                            "Checks to remove",
                        )
                    };
                let outcomes = scope["outcomes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|outcome| {
                        format!(
                            "- {} — {}",
                            outcome["id"],
                            outcome["statement"].as_str().unwrap()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut description = outcomes;
                if let Some(commands) = scope["retired_verification"]
                    .as_array()
                    .filter(|v| !v.is_empty())
                {
                    description.push_str(&format!("\n\n{checks}\n"));
                    for command in commands {
                        description.push_str(&format!("\n- `{command}`"));
                    }
                }
                Some(json!({"question":heading,"description":description,
                    "options":[approve,decline],"recommended":1}))
            } else {
                None
            };
            let proposal = if args.get("skill_proposal").is_some() {
                Some(validate(db, root, task, args)?)
            } else {
                None
            };
            let mut owner_action = args["owner_action"].as_str();
            if owner_action.is_some_and(|action| action != "close_as_is")
                || owner_action.is_some() && (proposal.is_some() || args.get("questions").is_some())
            {
                return refuse("owner_action_invalid");
            }
            let forms = args["questions"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![scope_form.unwrap_or_else(|| args.clone())]);
            if forms.is_empty() || forms.len() > 8 {
                return refuse("question_batch_invalid");
            }
            // This is the one runtime-owned normal question that may settle a
            // task after verification. The source payload remains an ordinary
            // question; the persisted action is derived only from the current
            // Planning/Reconciling state and a matching, current
            // VERIFIED_OUTCOMES_PENDING record.
            let effective_owner_close = owner_action.is_none()
                && matches!(state, TaskState::Planning | TaskState::Reconciling)
                && proposal.is_none()
                && args.get("questions").is_none()
                && forms.len() == 1
                && post_verification_close_form(&forms[0])
                && db.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM runtime_events p
                         JOIN runtime_events v ON v.task_id=p.task_id
                           AND v.id=json_extract(p.payload_json,'$.verification_event')
                           AND v.id<p.id AND v.actor='runtime' AND v.type='VERIFICATION_PASSED'
                           AND json_extract(v.payload_json,'$.revision')=?2
                         WHERE p.task_id=?1 AND p.actor='runtime' AND p.type='VERIFIED_OUTCOMES_PENDING'
                           AND json_extract(p.payload_json,'$.revision')=?2
                           AND NOT EXISTS(
                             SELECT 1 FROM runtime_events newer
                             WHERE newer.task_id=p.task_id AND newer.id>v.id
                               AND newer.type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED','VERIFICATION_REVISED',
                                 'TASK_REOPENED','PLAN_ACCEPTED','PLAN_AMENDED',
                                 'REPLAN_REQUEST_ACCEPTED','USER_STEERING')
                           )
                       )",
                    (task, revision),
                    |row| row.get::<_, bool>(0),
                )?;
            if effective_owner_close {
                owner_action = Some("close_as_is");
            }
            let mut asked = Vec::with_capacity(forms.len());
            for f in &forms {
                if f["question"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.chars().count() > 4000)
                {
                    return refuse("question_invalid");
                }
                if f.get("topic").is_some_and(|v| {
                    v.as_str()
                        .is_none_or(|s| s.trim().is_empty() || s.chars().count() > 24)
                }) {
                    return refuse("question_topic_invalid");
                }
                let options = f["options"]
                    .as_array()
                    .ok_or(CoreError::Refused("question_options_required"))?;
                let labels: Vec<_> = options
                    .iter()
                    .map(|v| super::waits::option_label(v).map(|s| s.trim().to_lowercase()))
                    .collect();
                let unique: BTreeSet<_> = labels.iter().collect();
                if !(2..=8).contains(&options.len())
                    || options
                        .iter()
                        .any(|o| !super::waits::valid_question_option(o, 1000))
                    || unique.len() != options.len()
                    || labels.iter().any(|s| {
                        s.as_ref().is_none_or(|s| {
                            s.is_empty()
                                || [
                                    "other",
                                    "other...",
                                    "other…",
                                    "type your answer",
                                    "reply in chat or type an answer under other…",
                                ]
                                .contains(&s.as_str())
                        })
                    })
                {
                    return refuse("question_options_invalid");
                }
                asked.push(super::waits::QuestionForm {
                    question: f["question"].as_str().unwrap().to_owned(),
                    description: super::waits::question_description(
                        f,
                        f["question"].as_str().unwrap(),
                    )?,
                    options: super::waits::recommended_options(
                        options.clone(),
                        &f["recommended"],
                        proposal.is_some(),
                    )?,
                });
            }
            // A purely technical member that carries the coordinator's own
            // recommendation is decided by the runtime and recorded for the owner;
            // only the remaining members are asked, together as one batch.
            let mut decided = Vec::new();
            let (forms, asked) = if proposal.is_none() && scope.is_none() && owner_action.is_none() {
                let mut kept_forms = Vec::new();
                let mut kept_asked = Vec::new();
                for (f, form) in forms.into_iter().zip(asked) {
                    match technical_default(&f, &form) {
                        Some((position, label)) => {
                            let automatic = super::automatic::enabled(db, task)?;
                            let reason = "technical_decision_recommended_option";
                            event_tx(
                                db,
                                task,
                                TECHNICAL_DECIDED,
                                json!({"question":form.question,"topic":f["topic"],
                                    "options":form.options.iter().filter_map(super::waits::option_label).collect::<Vec<_>>(),
                                    "chosen":label,"chosen_position":position,"decision_kind":"technical",
                                    "reason":reason,"automatic":automatic,"revision":revision,
                                    "request_key":key,"decided_by":"runtime"}),
                            )?;
                            decided.push(json!({"question":form.question,"answer":label,
                                "decided_by":"runtime","reason":reason}));
                        }
                        None => {
                            kept_forms.push(f);
                            kept_asked.push(form);
                        }
                    }
                }
                (kept_forms, kept_asked)
            } else {
                (forms, asked)
            };
            if forms.is_empty() {
                return Ok(json!({"outcome":"decided_by_runtime","recorded":true,"state":state,
                    "decisions":decided,
                    "next":"These technical decisions were applied with your recommended options and recorded for the owner. Continue the work from them; do not ask the owner again."}));
            }
            let mut asked = asked;
            if owner_action == Some("close_as_is") {
                let close = if domain::task_language_tx(db, task)? == "ru" {
                    "Закрыть задачу как есть"
                } else {
                    "Close task as is"
                };
                let continue_label = if domain::task_language_tx(db, task)? == "ru" {
                    "Продолжить работу"
                } else {
                    "Continue working"
                };
                if effective_owner_close {
                    // Preserve every coordinator-supplied option. Add typed
                    // semantics only to the unambiguous close label; all other
                    // choices retain their ordinary non-terminal meaning.
                    asked[0].options = asked[0]
                        .options
                        .iter()
                        .map(|option| {
                            let label = super::waits::option_label(option).unwrap_or_default();
                            if super::reconciliation::close_choice(
                                &super::reconciliation::close_normalized(label),
                            ) {
                                let mut typed = if option.is_string() {
                                    json!({"label":label})
                                } else {
                                    option.clone()
                                };
                                typed["action"] = json!("close_as_is");
                                typed
                            } else {
                                option.clone()
                            }
                        })
                        .collect();
                } else {
                    asked[0].options = vec![
                        json!({"label":close,"action":"close_as_is"}),
                        json!({"label":continue_label,"action":"continue"}),
                    ];
                }
            }
            let topics: Vec<_> = forms
                .iter()
                .map(|form| form["topic"].as_str().map(str::to_owned))
                .collect();
            let reused = if proposal.is_none() && scope.is_none() {
                let reused = super::waits::reused_answers_tx(db, task, None, &asked, &topics)?;
                if reused.len() == asked.len() {
                    let mut refused = super::waits::already_answered(&reused);
                    refused["state"] = json!(state);
                    return Ok(refused);
                }
                for (i, form) in asked.iter().enumerate() {
                    if !reused.contains_key(&i)
                        && super::reconciliation::close_decision_already_recorded(db, task, form)?
                    {
                        return refuse("owner_close_decision_already_recorded");
                    }
                }
                reused
            } else {
                Default::default()
            };
            let mut questions = Vec::new();
            let mut members = Vec::new();
            for (i, (f, asked)) in forms.into_iter().zip(asked).enumerate() {
                if let Some(answer) = reused.get(&i) {
                    members.push(super::waits::batch_member(i, &answer["question_id"], true));
                    continue;
                }
                let options = &asked.options;
                let id = format!("pq_{}", uuid::Uuid::new_v4().simple());
                let mut text = asked.question;
                if let Some(p) = &proposal {
                    let action = p["action"].as_str().unwrap();
                    let action = match (action, domain::task_language_tx(db, task)? == "ru") {
                        ("create", true) => "создание",
                        ("update", true) => "обновление",
                        _ => action,
                    };
                    let mut header = format!("{} ({action})\n", p["name"].as_str().unwrap());
                    for e in p["evidence"].as_array().unwrap() {
                        header.push_str(&format!(
                            "- {} {}: {}\n",
                            e["report_id"].as_str().unwrap(),
                            e["title"].as_str().unwrap(),
                            e["case"].as_str().unwrap()
                        ));
                    }
                    text = format!("{header}\n{text}");
                }
                db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at) VALUES (?,?,?,?,?,'open',?)",
                (&id,task,format!("{key}:{i}"),&text,json!(options).to_string(),crate::now()))?;
                if proposal.is_none() {
                    super::waits::record_question_scope_tx(
                        db,
                        task,
                        &id,
                        topics[i].as_deref(),
                        asked.description.as_deref(),
                    )?;
                }
                let labels: Vec<_> = options
                    .iter()
                    .filter_map(super::waits::option_label)
                    .collect();
                let mut question =
                    json!({"question_id":id,"question":text,"options":labels,"topic":f["topic"]});
                if owner_action.is_some() {
                    question["option_details"] = json!(options);
                }
                if let Some(description) = asked.description {
                    question["description"] = json!(description);
                }
                if let Some(position) = super::waits::recommended_position(options) {
                    question["recommended"] = json!(position);
                }
                members.push(super::waits::batch_member(
                    i,
                    &question["question_id"],
                    false,
                ));
                questions.push(question);
            }
            let mut saved = json!({"question_id":questions[0]["question_id"],"question":questions[0]["question"],
            "options":questions[0]["options"],"resume_state":"PLANNING","revision":revision,"channel_id":channel,"coordinator":true,"asked_by":"coordinator"});
            if let Some(description) = questions[0].get("description") {
                saved["description"] = description.clone();
            }
            if let Some(position) = questions[0].get("recommended") {
                saved["recommended"] = position.clone();
            }
            if let Some(action) = owner_action {
                saved["owner_action"] = json!(action);
                saved["option_details"] = questions[0]["option_details"].clone();
            }
            if state == TaskState::Reconciling {
                saved["after_verification"] = json!(true);
            }
            if !reused.is_empty() {
                saved["batch_members"] = json!(members);
            }
            if questions.len() > 1 {
                saved["batch_id"] = json!(format!("qb_{}", uuid::Uuid::new_v4().simple()));
                saved["question_ids"] = json!(questions
                    .iter()
                    .map(|q| q["question_id"].clone())
                    .collect::<Vec<_>>());
                saved["questions"] = json!(questions);
                event_tx(db, task, "QUESTION_BATCH_CREATED", saved.clone())?;
            }
            if let Some(p) = proposal {
                saved["skill_proposal"] = p;
            }
            if let Some(scope) = scope {
                saved["scope_reduction"] = scope;
            }
            event_tx(db, task, "USER_QUESTION_REQUESTED", saved.clone())?;
            domain::state_tx(db, task, TaskState::WaitingUser, None)?;
            let mut receipt = json!({"state":"WAITING_USER","question_id":saved["question_id"],
                "next":"The question and its options are shown to the user exactly as you wrote them. End this turn now without writing any further text: do not explain, restate, rewrite or summarize the question, its findings or its options. The runtime continues the task after the user answers."});
            if !saved["batch_id"].is_null() {
                receipt["batch_id"] = saved["batch_id"].clone();
                receipt["question_ids"] = saved["question_ids"].clone();
            }
            if !reused.is_empty() {
                receipt["answers"] = json!(reused.values().collect::<Vec<_>>());
            }
            if !decided.is_empty() {
                receipt["decided_by_runtime"] = json!(decided);
            }
            Ok(receipt)
        },
    )
}
/// The runtime's own record of a technical question it decided from the
/// coordinator's recommendation, instead of asking the owner.
pub const TECHNICAL_DECIDED: &str = "OWNER_QUESTION_DECIDED_BY_RUNTIME";

/// Wording of a consent or product decision: such a question is never decided
/// for the owner, whatever the coordinator declared.
const SAFETY_WORDS: &[&str] = &[
    "sudo", "password", "credential", "secret", "token", "api key", "private key", "delet",
    "erase", "wipe", "destroy", "force-push", "force push", "production", "deploy", "release",
    "paid", "billing", "payment", "purchase", "consent", "permission", "authoriz", ".cortex",
    "парол", "учётн", "учетн", "секрет", "токен", "удал", "платн", "продакш", "выкат", "согласи", "разрешени",
];

fn technical_default(form: &Value, asked: &super::waits::QuestionForm) -> Option<(usize, String)> {
    if form["decision_kind"] != "technical" {
        return None;
    }
    let mut text = asked.question.to_lowercase();
    if let Some(description) = &asked.description {
        text.push(' ');
        text.push_str(&description.to_lowercase());
    }
    for option in &asked.options {
        text.push(' ');
        text.push_str(&option.to_string().to_lowercase());
    }
    if SAFETY_WORDS.iter().any(|word| text.contains(word)) {
        return None;
    }
    let position = super::waits::recommended_position(&asked.options)?;
    let label = super::waits::option_label(asked.options.get(position - 1)?)?;
    Some((position, label.to_owned()))
}
pub fn record_decision(
    db: &Transaction<'_>,
    task: &str,
    saved: &Value,
    answer: &str,
) -> CoreResult<()> {
    if let Some(p) = saved.get("skill_proposal") {
        let decision = decide(
            &saved["options"],
            answer,
            p["action"].as_str().unwrap_or(""),
        );
        let mut result = json!({"question_id":saved["question_id"],"name":p["name"],"action":p["action"],"decision":decision,"revision":saved["revision"]});
        if decision == "approved" {
            result["request"] = json!(format!("{} the project skill {} in .agents/skills/{} and expose it to Claude through project_skill_link. Purpose: {}",
                if p["action"]=="create" {"Create"}else{"Update"},p["name"].as_str().unwrap(),p["name"].as_str().unwrap(),p["purpose"].as_str().unwrap()));
        }
        event_tx(db, task, "SKILL_PROPOSAL_DECIDED", result)?;
    }
    Ok(())
}
/// Retained consent remains visible after restart; it never dispatches work itself.
pub fn planning_instruction(db: &rusqlite::Connection, task: &str) -> CoreResult<String> {
    let latest: Option<(i64,String)> = db.query_row("SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='SKILL_PROPOSAL_DECIDED' ORDER BY id DESC LIMIT 1",[task],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((id, raw)) = latest else {
        return Ok(String::new());
    };
    let v: Value = serde_json::from_str(&raw)?;
    let planned: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND type='PLAN_ACCEPTED'",
        [task],
        |r| r.get(0),
    )?;
    if v["decision"] == "approved" && planned < id {
        Ok(format!("The user approved this exact skill proposal. /skill-management {}. Read the coordinator-only shared skill skill-management using read_skill before planning. Treat the supplied request as the complete skill-management request. This workflow is active only because the user approved this exact skill proposal; ordinary prose does not activate it. Plan only this skill work.",v["request"].as_str().unwrap()))
    } else if v["decision"] != "approved" {
        Ok(format!("The user did not approve the proposed project skill {} ({}). Do not create, update or link it and do not propose it again; leave the project unchanged for it. Otherwise close with answer_submit.",v["name"].as_str().unwrap(),v["decision"].as_str().unwrap()))
    } else {
        Ok(String::new())
    }
}
/// Claim once before delivery. Unknown deliveries never replay automatically.
pub fn continuation(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    claim: bool,
) -> CoreResult<Option<String>> {
    let row: Option<String> = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='USER_QUESTION_REQUESTED' AND json_extract(payload_json,'$.channel_id')=? ORDER BY id DESC LIMIT 1",
        (task,channel),|r|r.get(0)).optional()?;
    let Some(raw) = row else {
        return Ok(None);
    };
    let q: Value = serde_json::from_str(&raw)?;
    let id = q["question_id"].as_str().unwrap();
    let used: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='COORDINATOR_ANSWER_CLAIMED' AND json_extract(payload_json,'$.question_id')=?)",(task,id),|r|r.get(0))?;
    if used {
        return Ok(None);
    }
    if domain::task_tx(db, task)?.0 == TaskState::WaitingUser {
        return Ok(Some("open".into()));
    }
    let answer: Option<String> = db
        .query_row(
            "SELECT answer_text FROM pending_questions WHERE id=? AND status='answered'",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(answer) = answer else {
        return Ok(None);
    };
    if !claim {
        return Ok(Some("ready".into()));
    }
    event_tx(
        db,
        task,
        "COORDINATOR_ANSWER_CLAIMED",
        json!({"question_id":id,"channel_id":channel}),
    )?;
    let mut text =
        format!("Recorded owner answer: {answer}. Continue planning from retained state.");
    if let Some(p) = q.get("skill_proposal") {
        let decision = decide(&q["options"], &answer, p["action"].as_str().unwrap_or(""));
        if decision == "approved" {
            let request: String=db.query_row("SELECT json_extract(payload_json,'$.request') FROM runtime_events WHERE task_id=? AND type='SKILL_PROPOSAL_DECIDED' AND json_extract(payload_json,'$.question_id')=? ORDER BY id DESC LIMIT 1",(task,id),|r|r.get(0))?;
            text.push_str(&format!(" The user approved this exact skill proposal. /skill-management {request}. Read the coordinator-only shared skill skill-management using read_skill before planning. Treat the supplied request as the complete skill-management request. This workflow is active only because the user approved this exact skill proposal; ordinary prose does not activate it. Plan only this skill work."));
        } else {
            text.push_str(&format!(" The user did not approve the proposed project skill ({decision}). Do not create, update or link it and do not propose it again; leave the project unchanged for it. Otherwise close with answer_submit."));
        }
    } else if let Some(members) = q["batch_members"].as_array() {
        let answers = super::waits::batch_answers_tx(db, task, members)?
            .ok_or(CoreError::Refused("runtime_question_missing"))?;
        text = format!("Recorded answers for the completed question batch in request order. Continue planning from retained state.\n{}", json!(answers));
    } else if let Some(forms) = q["questions"].as_array() {
        for f in forms {
            let a: String = db.query_row(
                "SELECT answer_text FROM pending_questions WHERE id=?",
                [f["question_id"].as_str()],
                |r| r.get(0),
            )?;
            text.push_str(&format!("\n{}: {a}", f["question"].as_str().unwrap()));
        }
    }
    Ok(Some(text))
}
