//! Whole-message acknowledgements that add no decision context.

const ACKNOWLEDGEMENTS: &[&str] = &[
    "Я задал вам вопрос о том, как продолжать задачу.",
    "Я задал вам вопрос о том, как продолжить задачу.",
    "I asked you a question about how to continue the task.",
    "I asked you a question about how to proceed with the task.",
];

pub fn is_acknowledgement(text: &str) -> bool {
    ACKNOWLEDGEMENTS.contains(&text.trim())
}

pub fn possible_acknowledgement(text: &str) -> bool {
    text.len() <= 256
        && ACKNOWLEDGEMENTS
            .iter()
            .any(|candidate| candidate.starts_with(text.trim()))
}
