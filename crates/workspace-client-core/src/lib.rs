//! Shared, UI-free client state and protocol for Cortex Workspace.
//!
//! # Module map
//!
//! TypeScript owners (under `packages/workspace-ui/src`):
//!
//! - `store`: `store`; `router`: `nav::router`; `selectors`:
//!   `store::selectors`; `sends`: `store::sends`.
//! - `session-model`: `store::session_model` owns worker faces and labels,
//!   composer and session state, state chips, phases, verification face,
//!   unconfirmed state and resume state. The remaining view-only presentation
//!   belongs to the desktop app shell and native Android screens: attempt groups,
//!   worker counts and outcomes, message delivery, coordinator and review lines,
//!   external waiters, context, route, mode, language and duration labels,
//!   task settings, stop labels and blocking, check explanations and edited files,
//!   recorded route and checked result, close consequences and blocking,
//!   external-done and paused-close controls, rework binding and pause settings.
//!   These helpers and their user-facing strings are not provided by this crate.
//! - `prefs`, `settings-state`, `local-drafts`: corresponding `persist` modules.
//! - `review-model`, `sprint-model`, `task-actions-model`, `git-actions-model`,
//!   `archive-model`, `project-picker-model`, `sprint-blockers-model`: corresponding
//!   `views` modules (without the `-model` suffix).
//! - `unseen`, `sidebar-seen`, `live-graph`, `plan-graph`, `facts-order`,
//!   `stable`: corresponding `store` modules.
//! - `notification-target`, `tabs`, `pane-retention`: corresponding `nav` modules.
//! - `status-text`, `report-titles`, `phone-words`: corresponding `views` modules.
//!
//! Tauri desktop bridge: `client.rs` maps to `client` and `transport`;
//! `history.rs` to `nav::conversation_history` and `transport`;
//! `navigation.rs` and `notification.rs` to `nav::notification_target`
//! and `nav::notification`; `attachments.rs` to `persist::attachments`;
//! `opener.rs` to `nav::opener`; `policy.rs` to `client` and
//! `workspace-client` policy. `stall.rs` has traffic diagnostics in
//! `transport::diagnostics`; main-loop observation remains platform work.
//! Android `lib.rs` and `android.rs` combine platform entry points with
//! `transport::pairing` and `transport::remote`; `phone.rs` maps to
//! those transports and `persist::storage`; `moments.rs` maps to
//! `nav::notification`, `transport` and `persist::storage`.
//! `bootstrap` owns the native shells' shared, selection-free startup loop.
//! Platform UI, OS delivery, and main-loop integration remain outside this crate.

pub mod bootstrap;
pub mod client;
pub mod diff;
pub mod model;
pub mod nav;
pub mod persist;
pub mod store;
pub mod transport;
pub mod views;
