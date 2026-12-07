//! Shared Slint UI for the native Cortex Workspace clients.
//!
//! The crate owns the `.slint` sources (Concept E) and the small Rust glue every client
//! needs. It selects no Slint backend or renderer; the desktop and Android apps do.

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;

slint::include_modules!();

pub mod reduced_motion;

/// Builds the Concept E window with a local echo composer.
///
/// Sending text appends it to the conversation and clears the draft; empty drafts are
/// ignored. The window is not shown: the caller decides when and on which backend.
pub fn new_window() -> ConceptEWindow {
    let window = ConceptEWindow::new().expect("create the Concept E window");
    let messages: Rc<VecModel<SharedString>> = Rc::new(VecModel::default());
    window.set_messages(ModelRc::from(messages.clone()));
    let weak = window.as_weak();
    window.on_send_message(move |text| {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        messages.push(SharedString::from(text));
        if let Some(window) = weak.upgrade() {
            window.set_draft(SharedString::new());
        }
    });
    window
}

/// Applies the host's reduced-motion preference to the shared theme.
pub fn set_reduced_motion(window: &ConceptEWindow, reduced: bool) {
    window.global::<Theme>().set_reduced_motion(reduced);
}

/// The number of conversation rows currently shown.
pub fn message_count(window: &ConceptEWindow) -> usize {
    window.get_messages().row_count()
}
