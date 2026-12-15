//! The owner-question gate. The owner decides only what nobody else can: product or
//! creative choices with real trade-offs, spending money or paid scope beyond the
//! task, credentials, accounts or access the runtime cannot obtain, destructive or
//! irreversible actions outside the task, legal or safety matters, and genuinely
//! ambiguous goals. Everything about the process (review coverage, splitting work,
//! retries, worktrees and their temporary copies or transfers, uncommitted files, file counts, verification scope, engine or
//! model choice, waiting for capacity) is decided by the runtime and its models.
//!
//! A model-authored owner question that is not declared `technical` must name its
//! category in `owner_decision_kind` and say in `why_only_owner` why nobody else can
//! decide. A question without that declaration, or whose wording is about an internal
//! process subject, is refused back to its author, who decides and continues.
use crate::{error::refuse, CoreResult};
use serde_json::Value;

/// The categories an owner question may declare (`owner_decision_kind`).
pub const OWNER_DECISION_KINDS: [&str; 6] = [
    "product_choice",
    "spending",
    "access",
    "destructive_action",
    "legal_safety",
    "ambiguous_goal",
];

/// Refusal of a question without a valid declaration.
pub const KIND_REQUIRED: &str = "owner_decision_kind_required";
/// Refusal of a question about an internal process subject.
pub const PROCESS_MATTER: &str = "owner_question_process_matter";

/// Lowercase phrases that name an internal process subject. They are narrow on
/// purpose: each one is about how the work is organised, never about the product.
const PROCESS_PHRASES: &[&str] = &[
    "review coverage",
    "coverage gap",
    "uncovered file",
    "files uncovered",
    "left uncovered",
    "not covered by the review",
    "unread file",
    "files unread",
    "files were not read",
    "were not reviewed",
    "not reviewed individually",
    "beyond the review list",
    "independent review",
    "the review could not",
    "the review did not",
    "review in parts",
    "review in chunks",
    "split the review",
    "split the work",
    "continue in parts",
    "in smaller parts",
    "uncommitted",
    "worktree",
    "work tree",
    // Disposition of an assignment's temporary copy and its transfer.
    "temporary copy",
    "copy separately",
    "copy of the step",
    "step's copy",
    "assignment copy",
    "assignment checkout",
    "checkout disposition",
    "discard the copy",
    "keep the copy",
    "preserve the copy",
    "keep the transfer",
    "transfer of the copy",
    "the copy's transfer",
    "transfer of the step",
    "retry limit",
    "recovery limit",
    "replan limit",
    "return budget",
    "review budget",
    "review cycle",
    "which engine",
    "which model",
    "another engine",
    "another model",
    "engine capacity",
    "wait for capacity",
    "verification scope",
    "how many files",
    // Russian wording of the same subjects.
    "независимая проверка",
    "независимой проверк",
    "независимую проверк",
    "охват проверки",
    "проверка охватила",
    "не охвачен",
    "не прочитан",
    "файлов, подлежащих проверке",
    "по частям",
    "незакоммич",
    "не закоммич",
    "рабочее дерево",
    "рабочих деревьев",
    "временную копию",
    "временной копии",
    "временная копия",
    "временные копии",
    "временных копий",
    "копию шага",
    "копии шага",
    "копия шага",
    "копию отдельно",
    "копию в стороне",
    "перенос обязательным",
    "перенос обязателен",
    "повторить перенос",
    "перенос не удался",
    "перенос не выполн",
    "не удалось перенести",
    "лимит повтор",
    "лимит восстановлен",
    "лимит перепланир",
    "какую модель",
    "другую модель",
    "какой движок",
    "другой движок",
    "ёмкост",
    "объём проверки",
];

/// What the refused author is told (also the refusal hint of the service).
pub const HINT: &str = "Decide this yourself and continue; the owner only decides product or creative choices with real trade-offs, spending money or paid scope beyond the task, credentials, accounts or access the runtime cannot obtain, destructive or irreversible actions outside the task, legal or safety matters, and genuinely ambiguous goals. Review coverage, splitting work, retries, worktrees and temporary copies (keeping, transferring or discarding them), uncommitted files, file counts, verification scope, engine or model choice and waiting for capacity are process matters the runtime and you settle.";

/// The internal process subject this text names, if any.
pub fn process_subject(text: &str) -> Option<&'static str> {
    let text = text.to_lowercase();
    PROCESS_PHRASES
        .iter()
        .copied()
        .find(|phrase| text.contains(phrase))
}

fn form_text(form: &Value) -> String {
    let mut text = String::new();
    for key in ["question", "description", "why_only_owner"] {
        if let Some(s) = form[key].as_str() {
            text.push_str(s);
            text.push('\n');
        }
    }
    for option in form["options"].as_array().into_iter().flatten() {
        match option {
            Value::String(s) => text.push_str(s),
            other => {
                for key in ["label", "detail", "description"] {
                    if let Some(s) = other[key].as_str() {
                        text.push_str(s);
                        text.push(' ');
                    }
                }
            }
        }
        text.push('\n');
    }
    text
}

/// Admit one owner question form, or refuse it: a declared owner category must be
/// one of [`OWNER_DECISION_KINDS`], and wording about an internal process subject is
/// refused. Technical forms use coordinator consultation or recommendation handling.
pub fn check(form: &Value) -> CoreResult<()> {
    if form["decision_kind"] == "technical" {
        return Ok(());
    }
    if form.get("owner_decision_kind").is_some_and(|kind| {
        !kind
            .as_str()
            .is_some_and(|k| OWNER_DECISION_KINDS.contains(&k))
    }) {
        return refuse(KIND_REQUIRED);
    }
    // The coordinator's internal recovery ladder is identified by its paired
    // choices, not generic words such as “retry” that also occur in product decisions.
    let options = form["options"].as_array().into_iter().flatten()
        .filter_map(super::waits::option_label)
        .map(|label| label.trim().to_lowercase())
        .collect::<Vec<_>>();
    let recovery_ladder = options.iter().any(|label| label == "retry now")
        && options.iter().any(|label| label == "make a different plan");
    if recovery_ladder || process_subject(&form_text(form)).is_some() {
        return refuse(PROCESS_MATTER);
    }
    Ok(())
}

/// The tool-boundary contract of a model-authored owner question: unless it is
/// `technical`, it names its owner category and why only the owner can decide, and
/// it passes [`check`].
pub fn require_declaration(form: &Value) -> CoreResult<()> {
    if form["decision_kind"] == "technical" {
        return Ok(());
    }
    // Whether to close the task is always the owner's own decision; its wording is
    // still checked (`check`) unless the runtime types it as the close decision.
    let closes = |text: &str| {
        super::reconciliation::close_choice(&super::reconciliation::close_normalized(text))
    };
    let close = form["question"].as_str().is_some_and(closes)
        || form["options"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|option| super::waits::option_label(option).is_some_and(closes));
    if close {
        return Ok(());
    }
    let declared = form["owner_decision_kind"]
        .as_str()
        .is_some_and(|kind| OWNER_DECISION_KINDS.contains(&kind));
    let why = form["why_only_owner"]
        .as_str()
        .is_some_and(|why| !why.trim().is_empty());
    if !declared || !why {
        return refuse(KIND_REQUIRED);
    }
    check(form)
}

fn forms(args: &Value) -> Vec<&Value> {
    match args["questions"].as_array() {
        Some(items) => items.iter().collect(),
        None => vec![args],
    }
}

/// [`check`] every form of a request: a batch in `questions`, else the request itself.
pub fn check_request(args: &Value) -> CoreResult<()> {
    forms(args).into_iter().try_for_each(check)
}

/// [`require_declaration`] for every form of a model's ordinary owner question.
/// Skill proposals, scope reductions, the typed close decision and a forwarded worker
/// proposal carry their own runtime-owned contracts and are not gated.
pub fn require_request(args: &Value) -> CoreResult<()> {
    if [
        "skill_proposal",
        "scope_reduction",
        "owner_action",
        "worker_question_ref",
    ]
    .iter()
    .any(|key| args.get(*key).is_some())
    {
        return Ok(());
    }
    forms(args).into_iter().try_for_each(require_declaration)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_live_coverage_question_is_a_process_matter() {
        let form = json!({"question":"Продолжаем работу над «Тихим режимом» по частям или останавливаемся на подготовке?",
            "description":"Независимая проверка охватила основные материалы, однако 506 файлов, подлежащих проверке, остались за её пределами.",
            "options":["Продолжить работу по частям","Закрыть задачу"],
            "owner_decision_kind":"ambiguous_goal","why_only_owner":"Scope of the episode."});
        assert_eq!(check(&form).unwrap_err().code(), PROCESS_MATTER);
    }

    #[test]
    fn process_subjects_are_refused_in_english() {
        for question in [
            "The review left 506 required files uncovered: continue?",
            "Keep the uncommitted files in the checkout?",
            "Remove the old worktree copies?",
            "Should I retry with another model?",
        ] {
            let form = json!({"question":question,"options":["Yes","No"],
                "owner_decision_kind":"product_choice","why_only_owner":"Owner preference."});
            assert_eq!(
                check(&form).unwrap_err().code(),
                PROCESS_MATTER,
                "{question}"
            );
        }
    }

    #[test]
    fn a_checkout_disposition_question_is_a_process_matter() {
        // The live question of 2026-12-11 about a step's temporary copy.
        let form = json!({"question":"Оставить в стороне временную копию шага «visual_parity» и продолжить задачу?",
            "options":[{"label":"Preserve the copy separately and continue",
                "detail":"The copy is kept untouched, the task continues in the project folder."},
                {"label":"Keep the transfer required"}],
            "owner_decision_kind":"destructive_action","why_only_owner":"The copy holds changes."});
        assert_eq!(check(&form).unwrap_err().code(), PROCESS_MATTER);
        for question in [
            "Keep the temporary copy of the step and continue?",
            "The transfer failed because files overlap: discard the copy?",
            "Retry integration of the assignment checkout?",
            "Сохранить временную копию отдельно?",
            "Перенос не удался: оставить перенос обязательным?",
        ] {
            let form = json!({"question":question,"options":["Yes","No"],
                "owner_decision_kind":"product_choice","why_only_owner":"Owner preference."});
            assert_eq!(
                check(&form).unwrap_err().code(),
                PROCESS_MATTER,
                "{question}"
            );
        }
        // A product question about copying is not a process matter.
        let form = json!({"question":"Should the editor copy selected text with formatting?",
            "options":["Keep formatting","Plain text"],
            "owner_decision_kind":"product_choice","why_only_owner":"User-facing behaviour."});
        check(&form).unwrap();
    }

    #[test]
    fn recovery_ladder_is_a_process_matter_but_owner_recovery_is_not() {
        let retained = json!({"question":"Как продолжить работу после остановки?",
            "description":"Предыдущая попытка завершилась после консультации: новый план не был принят, поэтому оставшиеся исправления не запустились. Уже принятые исправления и подтверждённые результаты проверок сохранятся. Ваши уточнения про режим Auto и курсор в приложении уже учтены.",
            "options":["Retry now", "Make a different plan", "Retry in 30 minutes"],
            "owner_decision_kind":"ambiguous_goal", "why_only_owner":"The task stopped."});
        assert_eq!(require_request(&retained).unwrap_err().code(), PROCESS_MATTER);
        let retained_object_options = json!({"question":"Продолжить сейчас уже выбранным вами способом?",
            "description":"Нет, задача не выполнена. Работа остановилась с моей стороны: после консультации я не представил план, по которому можно было запустить оставшиеся исправления. Это не связано с недостающими пояснениями от вас. Рекомендую уже выбранный вами вариант: продолжить исправления, для которых достаточно данных, а остальные проблемы разбирать отдельно. Готовые исправления и подтверждённые результаты сохранятся; задачи на GitHub будут закрываться только после проверки.",
            "options":[{"label":"Retry now","detail":"Сразу возобновить работу с сохранённого состояния без смены подхода."}, {"label":"Make a different plan","detail":"Продолжить независимые исправления сейчас, не задерживая их разбором остальных проблем. Команды с неподтверждённым результатом не повторять."}, {"label":"Retry later","detail":"Отложить возобновление работы; до следующей попытки исправления не продвинутся."}],
            "owner_decision_kind":"ambiguous_goal", "why_only_owner":"The task stopped."});
        assert_eq!(require_request(&retained_object_options).unwrap_err().code(), PROCESS_MATTER);
        for question in ["Как продолжить после повторной остановки задачи?", "How should the task continue after the stop?"] {
            let form = json!({"question":question,
                "options":["Retry now", "Make a different plan", "Retry in 30 minutes"],
                "owner_decision_kind":"ambiguous_goal", "why_only_owner":"The task stopped."});
            assert_eq!(require_request(&form).unwrap_err().code(), PROCESS_MATTER);
        }
        for (question, kind) in [("Should the product retry recovery after a network failure?", "product_choice"),
            ("May I access the recovery account?", "access"),
            ("Is it safe to restart the recovery system?", "legal_safety")] {
            let form = json!({"question":question,"options":["Retry now", "Do not retry"],
                "owner_decision_kind":kind,"why_only_owner":"Only the owner can decide."});
            require_request(&form).unwrap();
        }
    }

    #[test]
    fn an_undeclared_question_is_refused() {
        let form =
            json!({"question":"Which colour should the logo use?","options":["Blue","Green"]});
        assert_eq!(require_request(&form).unwrap_err().code(), KIND_REQUIRED);
        check(&form).unwrap();
        let form = json!({"question":"Which colour should the logo use?","options":["Blue","Green"],
            "owner_decision_kind":"process","why_only_owner":"Owner preference."});
        assert_eq!(check(&form).unwrap_err().code(), KIND_REQUIRED);
        let form = json!({"question":"Which colour should the logo use?","options":["Blue","Green"],
            "owner_decision_kind":"product_choice"});
        assert_eq!(require_request(&form).unwrap_err().code(), KIND_REQUIRED);
    }

    #[test]
    fn a_genuine_owner_decision_is_admitted() {
        let form = json!({"question":"Which colour should the logo use?","options":["Blue","Green"],
            "owner_decision_kind":"product_choice","why_only_owner":"Brand colour is a creative choice."});
        require_request(&form).unwrap();
        let batch = json!({"questions":[form,
            {"question":"Buy the stock photo licence for $40?","options":["Buy","Skip"],
             "owner_decision_kind":"spending","why_only_owner":"It costs money."}]});
        require_request(&batch).unwrap();
        require_request(&json!({"question":"Run the full suite?","options":["Yes","No"],"decision_kind":"technical"})).unwrap();
        require_request(&json!({"skill_proposal":{},"question":"Create it?","options":["Create the skill","Not now"]})).unwrap();
        // Closing the task is the owner's decision without a declared category.
        require_request(&json!({"question":"Close the task?","options":["Close task","Continue"]}))
            .unwrap();
    }
}
