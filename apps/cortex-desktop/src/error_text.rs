//! Pure mapping of core (English) error / failure / note messages to Russian UI texts.
//! The raw message stays available as a muted `detail` line.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Humanized {
    /// Clear Russian text.
    pub text: String,
    /// Raw core message, shown smaller and muted (when it adds information).
    pub detail: Option<String>,
}

const ROUTE_HINT: &str = "Проверьте подключения движков (connections.json).";

/// Strips the `AppError` display prefixes (`runtime: `, `invalid: `, ...).
fn core_message(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        let next = ["runtime: ", "invalid: ", "io: ", "not found: "].iter().find_map(|p| s.strip_prefix(p));
        match next {
            Some(rest) => s = rest.trim(),
            None => return s,
        }
    }
}

/// Text between the first pair of backticks.
fn backticked(s: &str) -> Option<&str> {
    let (_, rest) = s.split_once('`')?;
    rest.split_once('`').map(|(inner, _)| inner)
}

/// `(text, keep_raw_detail)`; `None` when the message is not known.
fn known_error(core: &str) -> Option<(String, bool)> {
    let exact = |t: &str, detail: bool| Some((t.to_string(), detail));
    match core {
        "no usable coordinator route" => {
            return exact(&format!("Не найден доступный маршрут для координатора. {ROUTE_HINT}"), true)
        }
        "task cancelled" | "cancelled" => return exact("Задача остановлена", false),
        "no result after retries" => return exact("Исполнитель не вернул результат после повторных попыток", true),
        "a dependency failed" => return exact("Не выполнена задача, от которой зависит эта", true),
        "engine crashed" => return exact("Движок аварийно завершился", true),
        "replan limit exceeded" => return exact("Превышен лимит перепланирования", true),
        "executing without a plan" => return exact("Задача запущена без плана", true),
        "plan has no executable nodes" => return exact("В плане нет задач для выполнения", true),
        "message must not be empty" => return exact("Сообщение не должно быть пустым", true),
        "answer must not be empty" => return exact("Ответ не должен быть пустым", true),
        "question already answered" => return exact("На этот вопрос уже ответили", true),
        _ => {}
    }
    if let Some(rest) = core.strip_prefix("no usable route for tier ") {
        let tier = rest.split_whitespace().next().unwrap_or("");
        return Some((format!("Не найден доступный маршрут для исполнителя (уровень {tier}). {ROUTE_HINT}"), true));
    }
    if core.starts_with("project root ") && core.ends_with("does not exist") {
        return exact("Папка проекта не существует", true);
    }
    if core.starts_with("project root ") && core.ends_with("is not a directory") {
        return exact("Указанный путь не является папкой", true);
    }
    if core.contains("not offered") {
        if let Some((_, rest)) = core.split_once("model=") {
            let model = rest.split_whitespace().next().unwrap_or("");
            return Some((format!("Движок не предлагает модель {model}"), true));
        }
    }
    if let Some(inner) = core.strip_prefix("no route: ") {
        return Some((format!("Не удалось подобрать маршрут: {}", humanize_error(inner).text), true));
    }
    if core.starts_with("no launch command for engine") {
        let engine = backticked(core).unwrap_or("");
        return Some((format!("Не найдена команда запуска движка {engine}. {ROUTE_HINT}"), true));
    }
    if let Some(rest) = core.strip_prefix("assignments failed: ") {
        return Some((format!("Не удалось выполнить задачи плана: {rest}"), true));
    }
    if core.starts_with("plan accepted without nodes") {
        return exact("План принят без задач для выполнения", true);
    }
    if core.starts_with("coordinator ended its turn without") {
        return exact("Координатор завершил ход, не представив результат", true);
    }
    None
}

/// Turns an error or failure message into Russian. Unknown messages become `Ошибка: <raw>`.
pub fn humanize_error(raw: &str) -> Humanized {
    let core = core_message(raw);
    if core.is_empty() {
        return Humanized { text: "Ошибка: причина не указана".into(), detail: None };
    }
    match known_error(core) {
        Some((text, keep)) => Humanized { text, detail: keep.then(|| core.to_string()) },
        None => Humanized { text: format!("Ошибка: {core}"), detail: None },
    }
}

fn known_note(raw: &str) -> Option<String> {
    let n = |s: &str| Some(s.to_string());
    if let Some(rest) = raw.strip_prefix("node ") {
        if let Some((id, tail)) = rest.split_once(": ") {
            if tail.starts_with("no alternative route") {
                return Some(format!("Для задачи {id} нет другого маршрута, использован прежний"));
            }
        }
        if let Some((id, tail)) = rest.split_once(" gave no result (") {
            let reason = tail.split_once(')').map(|(r, _)| r).unwrap_or("");
            return Some(format!("Исполнитель {id} не вернул результат ({reason}); повтор на другом маршруте"));
        }
        if let Some(id) = rest.strip_suffix(" restarted after interruption") {
            return Some(format!("Задача {id} перезапущена после прерывания"));
        }
        if let Some(id) = rest.strip_suffix(" already settled") {
            return Some(format!("Задача {id} уже завершена"));
        }
    }
    if let Some(rest) = raw.strip_prefix("assignments failed (") {
        let ids = rest.split_once(')').map(|(i, _)| i).unwrap_or("");
        return Some(format!("Не выполнены задачи: {ids}; координатор перепланирует работу"));
    }
    if raw.starts_with("review verdict ") {
        return n("Лимит циклов ревью исчерпан или исправление невозможно; работа продолжена с неустранёнными замечаниями");
    }
    if raw == "review could not be completed; continuing to verification" {
        return n("Ревью не удалось завершить; переходим к проверке");
    }
    if raw == "review restarted after interruption" {
        return n("Ревью перезапущено после прерывания");
    }
    if raw.starts_with("verification still failing after the fix budget") {
        return n("Проверка по-прежнему не проходит после попыток исправления; результат сведён с непроверенными пунктами");
    }
    if let Some(e) = raw.strip_prefix("coordinator turn failed: ") {
        return Some(format!("Ход координатора завершился ошибкой: {}", humanize_error(e).text));
    }
    None
}

/// Turns a core domain "Note" (route fallback, review cycle limit, ...) into a Russian system note.
/// Unknown notes pass through unchanged.
pub fn humanize_note(raw: &str) -> Humanized {
    let raw = raw.trim();
    match known_note(raw) {
        Some(text) => Humanized { text, detail: Some(raw.to_string()) },
        None => Humanized { text: raw.to_string(), detail: None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(raw: &str) -> Humanized {
        humanize_error(raw)
    }

    #[test]
    fn coordinator_route_missing() {
        let r = h("no usable coordinator route");
        assert_eq!(r.text, "Не найден доступный маршрут для координатора. Проверьте подключения движков (connections.json).");
        assert_eq!(r.detail.as_deref(), Some("no usable coordinator route"));
    }

    #[test]
    fn worker_route_missing_keeps_tier() {
        let r = h("no usable route for tier standard (work kind: code)");
        assert!(r.text.starts_with("Не найден доступный маршрут для исполнителя"));
        assert!(r.text.contains("standard"));
        assert!(r.text.contains("connections.json"));
    }

    #[test]
    fn project_root_problems() {
        assert_eq!(h("invalid: project root `/x/y` does not exist").text, "Папка проекта не существует");
        assert_eq!(h("project root `/x/y` is not a directory").text, "Указанный путь не является папкой");
        assert_eq!(h("invalid: project root `/x/y` does not exist").detail.as_deref(), Some("project root `/x/y` does not exist"));
    }

    #[test]
    fn model_not_offered() {
        assert_eq!(h("model=gpt-9 not offered").text, "Движок не предлагает модель gpt-9");
        assert_eq!(h("engine codex: model=gpt-9 not offered by the agent").text, "Движок не предлагает модель gpt-9");
    }

    #[test]
    fn task_cancelled_and_worker_failures() {
        assert_eq!(h("task cancelled").text, "Задача остановлена");
        assert_eq!(h("task cancelled").detail, None);
        assert_eq!(h("no result after retries").text, "Исполнитель не вернул результат после повторных попыток");
        assert_eq!(h("a dependency failed").text, "Не выполнена задача, от которой зависит эта");
        assert_eq!(h("engine crashed").text, "Движок аварийно завершился");
        assert_eq!(h("runtime: engine crashed").text, "Движок аварийно завершился");
    }

    #[test]
    fn nested_and_orchestrator_failures() {
        let r = h("no route: no usable route for tier light (work kind: -)");
        assert!(r.text.starts_with("Не удалось подобрать маршрут: "));
        assert!(r.text.contains("Не найден доступный маршрут"));
        assert_eq!(h("replan limit exceeded").text, "Превышен лимит перепланирования");
        assert_eq!(h("plan has no executable nodes").text, "В плане нет задач для выполнения");
        assert_eq!(h("assignments failed: n1, n2").text, "Не удалось выполнить задачи плана: n1, n2");
        assert_eq!(h("coordinator ended its turn without a plan").text, "Координатор завершил ход, не представив результат");
        assert_eq!(
            h("no launch command for engine `codex`: no usable connection, manifest entry or PATH binary").text,
            "Не найдена команда запуска движка codex. Проверьте подключения движков (connections.json)."
        );
    }

    #[test]
    fn unknown_is_prefixed_and_has_no_detail() {
        let r = h("something odd");
        assert_eq!(r.text, "Ошибка: something odd");
        assert_eq!(r.detail, None);
        assert_eq!(h("  ").text, "Ошибка: причина не указана");
    }

    #[test]
    fn notes_are_translated_or_passed_through() {
        let n = humanize_note("node n1: no alternative route; reusing an avoided one");
        assert_eq!(n.text, "Для задачи n1 нет другого маршрута, использован прежний");
        assert!(n.detail.is_some());
        assert_eq!(
            humanize_note("node n2 gave no result (timeout); retrying on another route").text,
            "Исполнитель n2 не вернул результат (timeout); повтор на другом маршруте"
        );
        assert!(humanize_note("review verdict Block not repairable (budget exhausted or incomplete); continuing with findings unresolved")
            .text
            .starts_with("Лимит циклов ревью исчерпан"));
        assert_eq!(humanize_note("verification still failing after the fix budget; reconciling with unverified items").text,
            "Проверка по-прежнему не проходит после попыток исправления; результат сведён с непроверенными пунктами");
        assert_eq!(humanize_note("Задача остановлена"), Humanized { text: "Задача остановлена".into(), detail: None });
    }
}
