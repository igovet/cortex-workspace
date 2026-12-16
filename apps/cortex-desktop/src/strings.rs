//! Dynamic UI strings (Russian). Static labels live in `ui/strings.slint`.

use crate::view_model::{CheckStatus, NodeStatus, TaskState};

pub fn task_state_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Draft => "Черновик",
        TaskState::Planning => "Планирование",
        TaskState::Executing => "Выполняется",
        TaskState::Reviewing => "Ревью",
        TaskState::Verifying => "Проверка",
        TaskState::Reconciling => "Сведение",
        TaskState::WaitingUser => "Ждёт ответа",
        TaskState::Completed => "Готово",
        TaskState::Failed => "Ошибка",
        TaskState::Cancelled => "Отменена",
        TaskState::Paused => "Пауза",
    }
}

pub fn node_status_label(status: NodeStatus) -> &'static str {
    match status {
        NodeStatus::Pending => "Ожидает",
        NodeStatus::Running => "В работе",
        NodeStatus::Completed => "Готово",
        NodeStatus::Failed => "Ошибка",
    }
}

pub fn check_status_label(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Passed => "Пройдена",
        CheckStatus::Failed => "Провалена",
        CheckStatus::Skipped => "Пропущена",
    }
}

pub fn role_label(role: &str) -> String {
    match role {
        "general" => "Исполнитель".into(),
        "explorer" => "Разведчик".into(),
        "code_reviewer" => "Ревьюер".into(),
        "build_verification" => "Сборка".into(),
        "senior_consultant" => "Консультант".into(),
        other => other.to_string(),
    }
}

pub fn plural(n: i64, one: &str, few: &str, many: &str) -> String {
    let (a, b) = (n % 10, n % 100);
    let word = if (11..=14).contains(&b) {
        many
    } else if a == 1 {
        one
    } else if (2..=4).contains(&a) {
        few
    } else {
        many
    };
    format!("{n} {word}")
}

/// "только что", "5 мин назад", "2 ч назад", "3 дн назад".
pub fn relative_time(now: i64, then: i64) -> String {
    let d = (now - then).max(0);
    if d < 60 {
        "только что".into()
    } else if d < 3600 {
        format!("{} назад", plural(d / 60, "минуту", "минуты", "минут"))
    } else if d < 86_400 {
        format!("{} назад", plural(d / 3600, "час", "часа", "часов"))
    } else {
        format!("{} назад", plural(d / 86_400, "день", "дня", "дней"))
    }
}
