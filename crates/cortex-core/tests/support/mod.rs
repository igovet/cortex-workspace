use cortex_core::{OpenMode, ProjectKey, Store, StoreChannel};
#[path = "../../../../tests/fixtures/plan-choice-defaults.rs"]
mod fixture_choices;
pub use fixture_choices::fill_plan_choices;

use std::{os::unix::fs::DirBuilderExt, path::PathBuf};
pub struct Project(pub PathBuf);
impl Project {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cortex-core-test-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
    pub fn key(&self) -> ProjectKey {
        ProjectKey::new(&self.0, StoreChannel::Dev).unwrap()
    }
    #[allow(dead_code)]
    pub fn open(&self) -> Store {
        Store::open(self.key(), OpenMode::Initialize).unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[allow(dead_code)]
pub fn count(store: &Store, table: &str) -> i64 {
    store
        .read(|db| Ok(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?))
        .unwrap()
}

/// Submit a synthetic provider's explicit decision through the real scoped
/// channel in policy tests that check the owner response after consultation.
#[allow(dead_code)]
pub fn coordinator_asks_for_recovery(
    db: &rusqlite::Transaction<'_>,
    task: &str,
) -> cortex_core::CoreResult<cortex_core::TaskState> {
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::automatic::{self, ConsultationAdmission, ConsultationDecision},
        ownership::OwnerEpoch,
    };
    let owner = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )?;
    let owed = automatic::owed(db, task)?.expect("pending technical stop");
    let ConsultationAdmission::Run(admission) =
        automatic::admit_consultation_tx(db, task, owed.event)?
    else {
        panic!("technical stop was not eligible for consultation");
    };
    let request = format!("stop:{}:{admission}", owed.event);
    let channel = channels::issue_tx(
        db,
        task,
        &owner,
        Principal::TechnicalRecovery {
            request: &request,
            action: "retry",
        },
    )?;
    channels::bind_session_tx(db, &channel, "fixture-coordinator")?;
    let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
    let actions = automatic::consultation_question_actions(db, task, &request)?;
    let ru = owed.evidence["technical_stop"]["ru"] == true;
    let path = actions.contains(&"git_setup");
    let no_progress = actions.contains(&"pause");
    let retry_only =
        actions.len() == 3 && owed.evidence["reason"] != "goal_not_met" && !no_progress;
    let labels = |action| {
        match (action, ru) {
        ("retry_now", false) if path => "Retry now: re-check the current project folder once",
        ("retry_now", true) if path => "Повторить сейчас: один раз перепроверить текущую папку проекта",
        ("retry_now", false) if retry_only => "Retry now: continue on the current approach",
        ("retry_now", true) if retry_only => "Повторить сейчас: продолжить с текущим подходом",
        ("retry_now", false) => "Retry now: start a new round of every strategy",
        ("retry_now", true) => "Повторить сейчас: начать новый круг всех стратегий",
        ("git_setup", false) => "Set up Git: initialize Git here, ignore generated folders, then re-check once",
        ("git_setup", true) => "Настроить Git: инициализировать Git здесь, игнорировать генерируемые папки и один раз перепроверить",
        ("other_approach", false) => "Another approach: describe in your answer what to do differently",
        ("other_approach", true) => "Другой подход: опишите в ответе, что сделать иначе",
        ("accept_unverified", false) => "Accept unverified: record this as not verified and finish the task",
        ("accept_unverified", true) => "Принять без проверки: отметить как непроверенное и завершить задачу",
        ("pause", false) => "Pause until something outside changes",
        ("pause", true) => "Пауза, пока не изменится что-то снаружи",
        ("retry_once", false) => "Try once more",
        ("retry_once", true) => "Попробовать ещё раз",
        ("close_as_is", false) => "Close as is",
        ("close_as_is", true) => "Закрыть как есть",
        ("retry_later", false) => "Retry later: try again automatically in 30 minutes",
        ("retry_later", true) => "Повторить позже: автоматически через 30 минут",
        _ => panic!("missing fixture label for {action}"),
    }
    };
    let options = actions
        .into_iter()
        .map(|action| serde_json::json!({"action":action,"label":labels(action)}))
        .collect::<Vec<_>>();
    let summary = owed.evidence["technical_stop"]["text"].as_str().unwrap();
    let headline = summary.lines().next().unwrap();
    let text = if !summary.contains('\n') && summary.chars().count() <= 240 {
        summary
    } else {
        headline
    };
    let text: String = text.chars().take(240).collect();
    let description = (text != summary).then(|| summary.chars().take(3500).collect::<String>());
    let recommended = if no_progress {
        "pause"
    } else if retry_only {
        "retry_now"
    } else {
        "retry_later"
    };
    channels::record_technical_recovery_tx(
        db,
        &identity,
        &channel.channel_id,
        &serde_json::json!({"decision":"ask_owner","reason":"The retained technical evidence requires an owner decision.",
            "question":{"text":text,"description":description,"options":options,"recommended":recommended}}),
    )?;
    channels::revoke_tx(db, &channel.channel_id)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&channel.channel_id],
    )?;
    automatic::finish_consultation_tx(db, task, owed.event, ConsultationDecision::AskOwner)?;
    Ok(cortex_core::lifecycle::domain::task_tx(db, task)?.0)
}

/// A plan fixture with the goal outcomes every plan names: one outcome `goal`,
/// delivered by every task.
#[allow(dead_code)]
pub fn with_goal(plan: &serde_json::Value) -> serde_json::Value {
    let mut plan = plan.clone();
    fixture_choices::fill_plan_choices(&mut plan);
    if plan["outcomes"].is_null() {
        plan["outcomes"] =
            serde_json::json!([{"id":"goal","statement":"The requested work is done"}]);
        for task in plan["tasks"].as_array_mut().into_iter().flatten() {
            if task["delivers"].is_null() {
                task["delivers"] = serde_json::json!(["goal"]);
            }
        }
    }
    plan
}
