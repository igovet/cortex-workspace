//! Shared Slint UI for the native Cortex Workspace clients.
//!
//! The crate owns the `.slint` sources (Concept E) and the small Rust glue every client
//! needs. It selects no Slint backend or renderer; the desktop and Android apps do.

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;

slint::include_modules!();

// The kit modules pair with ui/kit/{controls,overlays}/index.slint.
// Markdown and path-based highlighting pair with ui/{markdown,code}/index.slint.
pub mod highlight;
pub mod kit;
pub mod markdown;
pub mod reduced_motion;
pub mod text_scale;
pub mod vertical_text;

/// A window that hosts the kit. The OS text scale, the reduced-motion preference, the
/// theme and the motion pause reach every such window the same way.
pub trait KitHost: ComponentHandle + 'static {
    fn apply_text_scale(&self, factor: f32);
    fn apply_reduced_motion(&self, reduced: bool);
    fn apply_dark_theme(&self, dark: bool);
    fn apply_motion_suspended(&self, suspended: bool);
}

macro_rules! kit_host {
    ($window:ty) => {
        impl KitHost for $window {
            fn apply_text_scale(&self, factor: f32) {
                self.global::<Typography>().set_text_scale(factor);
            }
            fn apply_reduced_motion(&self, reduced: bool) {
                self.global::<Theme>().set_reduced_motion(reduced);
            }
            fn apply_dark_theme(&self, dark: bool) {
                self.global::<Theme>().set_dark(dark);
            }
            fn apply_motion_suspended(&self, suspended: bool) {
                self.global::<MotionTokens>().set_suspended(suspended);
            }
        }
    };
}
kit_host!(ConceptEWindow);
kit_host!(ShellWindow);

/// Lets kit motion pause while `window` is hidden or minimized, and keeps the OS text
/// scale watcher alive for as long as the window's globals are.
fn watch_host<W: KitHost>(window: &W, motion: &MotionTokens<'_>) {
    #[cfg(target_os = "linux")]
    let text_scale_watch = text_scale::apply_and_watch(window);
    let weak = window.as_weak();
    motion.on_window_hidden(move || {
        // This per-window callback owns the OS watcher without retaining the window.
        #[cfg(target_os = "linux")]
        let _watch = &text_scale_watch;
        weak.upgrade()
            .is_none_or(|window| !window.window().is_visible() || window.window().is_minimized())
    });
}

/// Builds the desktop shell frame. The window is not shown: the host sets the theme
/// and the remembered state first, so the first frame already has its background, and
/// then decides when and on which backend to show it.
pub fn new_shell_window() -> ShellWindow {
    let window = ShellWindow::new().expect("create the shell window");
    watch_host(&window, &window.global::<MotionTokens>());
    window
}

/// Builds the Concept E window with a local echo composer.
///
/// Sending text appends it to the conversation and clears the draft; empty drafts are
/// ignored. The window is not shown: the caller decides when and on which backend.
pub fn new_window() -> ConceptEWindow {
    let window = ConceptEWindow::new().expect("create the Concept E window");
    watch_host(&window, &window.global::<MotionTokens>());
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

/// Switches the entire window palette without animating between themes.
pub fn set_dark_theme(window: &impl KitHost, dark: bool) {
    window.apply_dark_theme(dark);
}

/// Applies the host's reduced-motion preference to the shared theme.
pub fn set_reduced_motion(window: &impl KitHost, reduced: bool) {
    window.apply_reduced_motion(reduced);
}

/// Suspend kit motion before a host leaves its native surface. Clear on resume.
/// Host lifecycle events can complement Slint's visible/minimized state.
pub fn set_motion_suspended(window: &impl KitHost, suspended: bool) {
    window.apply_motion_suspended(suspended);
}

/// The number of conversation rows currently shown.
pub fn message_count(window: &ConceptEWindow) -> usize {
    window.get_messages().row_count()
}
