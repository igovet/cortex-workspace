//! Cortex Workspace desktop UI (Slint). Presentation layer only:
//! `view_model` (Backend port + DTOs) -> `presenter` (pure) -> `ui_bridge` (Slint glue).

pub mod app_backend;
pub mod dispatch;
pub mod error_text;
pub mod fake_backend;
pub mod presenter;
pub mod screenshot;
pub mod strings;
pub mod ui_bridge;
pub mod view_model;

slint::include_modules!();
