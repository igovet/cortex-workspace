//! The Orchestration settings' Defaults page (orch-defaults.tsx): the values the
//! machine's settings read (`config.read`) holds, turned into the Slint page's view.
//! The values come from the shared reader (`views::settings`); the words follow the
//! webview. The native app cannot save settings yet, so every control is off with
//! [`READ_ONLY`] as its reason. Like the webview, that reason adds no status lane: the
//! lane appears only while the machine is offline ([`offline_reason`]).

mod coordinator;

use super::client::{ClientIndex, SettingsRead};
use coordinator::Rules;
use serde_json::Value;
use slint::{ModelRc, SharedString, VecModel};
use workspace_client_core::views::settings::{
    coordinator_models_words, defaults_settings, effort_label, DefaultsSettings, SettingChoice,
    ACCESS_MODES, AUTO_ROUTING, CHECKOUTS, LANGUAGES, NO_COORDINATOR,
};
use workspace_slint_ui::{KitOption, SettingsState, SettingsView};

pub use coordinator::{
    FALLBACK_EFFORTS, FIX_IN_LIST, FIX_IN_MODELS, LIST_EFFORTS, NOT_IN_LIST, REPORTED_EFFORTS,
};

/// orch-defaults.tsx: the page's title and lead.
pub const TITLE: &str = "Defaults";
pub const LEAD: &str =
    "What a new task on this machine starts with, and the widest limits any task may use.";
/// Why every control is off: saving needs a settings write the native client does not have.
pub const READ_ONLY: &str =
    "Settings are read-only in the native app for now. Change them in the Workspace web app.";
/// The failed read's first sentence; the service's words follow when it gave any.
pub const FAILED: &str = "The machine's settings could not be read.";
/// The read failed because the service is out of reach.
pub const OFFLINE: &str = "Not connected to the service, so the settings cannot be read.";

fn options(choices: &[SettingChoice]) -> ModelRc<KitOption> {
    ModelRc::new(VecModel::from(
        choices
            .iter()
            .map(|c| KitOption {
                id: c.id.into(),
                label: c.label.into(),
                icon: SharedString::new(),
                off: SharedString::new(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn levels(ids: &[String]) -> ModelRc<KitOption> {
    ModelRc::new(VecModel::from(
        ids.iter()
            .map(|id| KitOption {
                id: id.as_str().into(),
                label: effort_label(id).into(),
                icon: SharedString::new(),
                off: SharedString::new(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn base(state: SettingsState) -> SettingsView {
    SettingsView {
        state,
        title: TITLE.into(),
        lead: LEAD.into(),
        read_only_reason: READ_ONLY.into(),
        auto_options: options(&AUTO_ROUTING),
        languages: options(&LANGUAGES),
        modes: options(&ACCESS_MODES),
        checkouts: options(&CHECKOUTS),
        ..SettingsView::default()
    }
}

fn failed(message: String) -> SettingsView {
    SettingsView {
        failure: message.into(),
        ..base(SettingsState::Failed)
    }
}

/// orch-defaults.tsx Apply preset's words: the files it would create, if any are missing.
pub fn preset_note(missing: &[String]) -> String {
    if missing.is_empty() {
        "Creates only the files that are missing. It never replaces one.".into()
    } else {
        format!(
            "Creates only the files that are missing: {}. It never replaces one.",
            missing.join(", ")
        )
    }
}

/// useReadOnly (orch-shared.tsx): every control's reason while the machine is offline.
pub fn offline_reason(machine: &str) -> String {
    format!("{machine} is offline, so settings are read-only")
}

/// The status lane's offline item (orch-shared.tsx `Shell`). The webview also says when
/// the machine was last confirmed; the native client does not have that time.
pub fn offline_status(machine: &str) -> String {
    format!("{}. Nothing is queued.", offline_reason(machine))
}

/// The page for read values: the plain values from the shared reader, and what depends
/// on the engine catalogue and the routing rules from the read itself ([`Rules`]).
pub fn ready(settings: &DefaultsSettings, read: &Value) -> SettingsView {
    let mut view = base(SettingsState::Ready);
    let rules = Rules::new(read);
    let defaults = &read["config"]["surfaces"]["user_defaults"];
    view.profile_name = settings.active_profile.clone().unwrap_or_default().into();
    view.unbound = settings.unbound();
    view.unbound_text = NO_COORDINATOR.into();
    view.preset_note = preset_note(&settings.missing_files).into();
    if let Some(c) = &settings.coordinator {
        let saved = &defaults["coordinator"];
        let (efforts, current, note) = rules.effort(saved);
        view.has_coordinator = true;
        view.model_label = rules.pick_label(&c.engine, &c.model).into();
        view.effort_id = current.into();
        view.efforts = levels(&efforts);
        view.effort_note = note.into();
        view.parameters = ModelRc::new(VecModel::from(
            coordinator::parameters(saved)
                .into_iter()
                .map(|(name, value)| KitOption {
                    id: name.into(),
                    label: value.into(),
                    icon: SharedString::new(),
                    off: SharedString::new(),
                })
                .collect::<Vec<_>>(),
        ));
    }
    let (bound, words, fix) = rules.status(defaults);
    view.status_ok = bound;
    view.status_text = words.into();
    view.status_fix = fix.into();
    view.timeout = defaults["technicalQuestionTimeoutMinutes"]
        .as_u64()
        .map(|minutes| minutes.to_string())
        .unwrap_or_default()
        .into();
    match &settings.auto_routing {
        Some(auto) => {
            view.has_auto = true;
            view.auto_id = auto.strategy.as_str().into();
            view.adaptive = auto.adaptive_escalation;
        }
        None => view.auto_id = "off".into(),
    }
    view.coordinator_models =
        coordinator_models_words(settings.coordinator_models.as_deref()).into();
    view.coordinator_models_action = if settings.coordinator_models.is_some() {
        "Edit"
    } else {
        "Set up"
    }
    .into();
    view.language_id = settings.language.as_str().into();
    view.mode_id = settings.mode.as_str().into();
    view.checkout_id = settings.checkout.as_str().into();
    view.route_model = settings.route_model.clone().unwrap_or_default().into();
    view
}

/// The Defaults page for the client's settings read.
pub fn settings(client: &ClientIndex) -> SettingsView {
    match client.settings() {
        SettingsRead::Read(value) => match defaults_settings(value) {
            // Values read before the machine went offline stay, said to be read-only.
            Ok(settings) if client.unreachable() => {
                let machine = client
                    .machine()
                    .map_or("This computer", |m| m.name.as_str());
                SettingsView {
                    read_only_reason: offline_reason(machine).into(),
                    status: offline_status(machine).into(),
                    ..ready(&settings, value)
                }
            }
            Ok(settings) => ready(&settings, value),
            Err(_) => failed(format!("{FAILED} Its reply had no defaults.")),
        },
        SettingsRead::Failed(words) if words.is_empty() => failed(FAILED.into()),
        SettingsRead::Failed(words) => failed(format!("{FAILED} {words}")),
        SettingsRead::NotRead | SettingsRead::Reading if client.unreachable() => {
            failed(OFFLINE.into())
        }
        SettingsRead::NotRead | SettingsRead::Reading => base(SettingsState::Loading),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::seed;
    use slint::Model;
    use workspace_client_core::{bootstrap::Event, client::ClientError};

    fn ids(model: &ModelRc<KitOption>) -> Vec<String> {
        model.iter().map(|o| o.id.to_string()).collect()
    }

    fn labels(model: &ModelRc<KitOption>) -> Vec<String> {
        model.iter().map(|o| o.label.to_string()).collect()
    }

    fn client_with(events: &[Event]) -> ClientIndex {
        let mut client = ClientIndex::new("local", None);
        for event in events {
            client.accept(event);
        }
        client
    }

    #[test]
    fn the_seeded_defaults_fill_every_section() {
        let client = client_with(&seed::demo().events());
        let view = settings(&client);
        assert_eq!(view.state, SettingsState::Ready);
        assert_eq!((view.title.as_str(), view.lead.as_str()), (TITLE, LEAD));
        assert_eq!(view.read_only_reason, READ_ONLY);
        assert_eq!(view.status, "", "a connected machine has no status lane");
        // Coordinator.
        assert!(view.has_coordinator);
        assert_eq!(view.model_label, "Claude Opus 4.1");
        assert_eq!(view.effort_id, "high");
        // The levels of its ranges in Coordinator models (Frontier high to max, Deep
        // medium to high), not every level the engine reports.
        assert_eq!(labels(&view.efforts), ["Medium", "High", "Max"]);
        assert_eq!(view.effort_note, LIST_EFFORTS);
        assert!(view.status_ok);
        assert_eq!(view.status_text, "Bound to Claude · Claude Opus 4.1");
        assert_eq!(view.status_fix, "");
        assert_eq!(view.parameters.row_count(), 0);
        assert_eq!(view.timeout, "");
        assert_eq!(view.auto_id, "balanced");
        assert!(view.has_auto && view.adaptive);
        assert_eq!(
            view.coordinator_models,
            "Claude Opus 4.1 (Frontier, Deep); GPT-5 (Standard)"
        );
        assert_eq!(view.coordinator_models_action, "Edit");
        // Language and New tasks.
        assert_eq!(view.language_id, "auto");
        assert_eq!(labels(&view.languages), ["Automatic", "English", "Russian"]);
        assert_eq!(view.mode_id, "guarded");
        assert_eq!(ids(&view.modes), ["development", "guarded", "auto"]);
        assert_eq!(view.checkout_id, "worktree");
        assert_eq!(labels(&view.checkouts), ["Worktree", "Project folder"]);
        assert_eq!(
            ids(&view.auto_options),
            ["off", "fast", "balanced", "quality"]
        );
        assert_eq!(view.route_model, "");
        // A chosen coordinator: no Needs attention line, no unbound Status.
        assert!(!view.unbound);
        assert_eq!(view.unbound_text, NO_COORDINATOR);
        assert!(view
            .preset_note
            .starts_with("Creates only the files that are missing"));
    }

    #[test]
    fn the_preset_note_names_the_missing_files() {
        assert_eq!(
            preset_note(&["routing.json".into(), "defaults.json".into()]),
            "Creates only the files that are missing: routing.json, defaults.json. It never replaces one."
        );
        assert_eq!(
            preset_note(&[]),
            "Creates only the files that are missing. It never replaces one."
        );
    }

    #[test]
    fn without_auto_routing_the_segment_says_off_and_escalation_is_hidden() {
        let mut reply = seed::settings_reply();
        reply["config"]["surfaces"]["user_defaults"]
            .as_object_mut()
            .unwrap()
            .remove("autoCoordinator");
        reply["config"]["surfaces"]["routing"]
            .as_object_mut()
            .unwrap()
            .remove("coordinatorModels");
        let client = client_with(&[Event::Settings(Ok(reply))]);
        let view = settings(&client);
        assert_eq!(view.auto_id, "off");
        assert!(!view.has_auto);
        assert_eq!(view.coordinator_models_action, "Set up");
        assert!(view.coordinator_models.starts_with("No list yet"));
    }

    #[test]
    fn an_unobserved_model_offers_the_general_levels_and_says_so() {
        let mut reply = seed::settings_reply();
        reply["config"]["surfaces"]["user_defaults"]["coordinator"]["model"] = "unlisted".into();
        let view = settings(&client_with(&[Event::Settings(Ok(reply.clone()))]));
        // Not offered now: the pick shows the saved value, outside Coordinator models.
        assert_eq!(view.model_label, "claude-agent-acp|unlisted");
        assert_eq!(ids(&view.efforts), ["low", "medium", "high"]);
        assert_eq!(view.effort_note, NOT_IN_LIST);
        assert!(!view.status_ok);
        assert_eq!(
            view.status_text,
            "The engine does not offer this model now."
        );
        assert_eq!(view.status_fix, FIX_IN_LIST);
        // Without a coordinator list nothing narrows it: the general levels, said so.
        reply["config"]["surfaces"]["routing"]
            .as_object_mut()
            .unwrap()
            .remove("coordinatorModels");
        let view = settings(&client_with(&[Event::Settings(Ok(reply))]));
        assert_eq!(ids(&view.efforts), ["low", "medium", "high"]);
        assert_eq!(view.effort_note, FALLBACK_EFFORTS);
        assert_eq!(view.status_fix, FIX_IN_MODELS);
    }

    #[test]
    fn an_exact_route_shows_its_model() {
        let mut reply = seed::settings_reply();
        reply["config"]["surfaces"]["user_defaults"]["coordinator"] = serde_json::Value::Null;
        reply["config"]["surfaces"]["user_defaults"]["routeDefault"] = serde_json::json!({"routeId": "r", "connectionId": "c", "model": "gpt-5", "parameters": {}});
        let view = settings(&client_with(&[Event::Settings(Ok(reply))]));
        assert!(!view.has_coordinator);
        assert_eq!(view.model_label, "");
        assert_eq!(view.route_model, "gpt-5");
    }

    #[test]
    fn loading_failure_and_offline_states() {
        let mut client = ClientIndex::new("local", None);
        assert_eq!(
            settings(&client).state,
            SettingsState::Loading,
            "nothing read yet"
        );
        client.accept(&Event::Settings(Err(ClientError::Refused {
            code: "no_settings".into(),
            message: "Settings time unavailable.".into(),
        })));
        let view = settings(&client);
        assert_eq!(view.state, SettingsState::Failed);
        assert_eq!(view.failure, format!("{FAILED} Settings time unavailable."));
        client.accept(&Event::Settings(Err(ClientError::InvalidMessage)));
        assert_eq!(settings(&client).failure, FAILED);
        client.accept(&Event::Settings(Ok(serde_json::json!({"config": {}}))));
        assert_eq!(
            settings(&client).failure,
            format!("{FAILED} Its reply had no defaults.")
        );

        let unread = seed::Seed::new("local");
        let mut events = unread.events();
        events.extend(unread.offline());
        let mut offline = client_with(&events);
        assert_eq!(settings(&offline).state, SettingsState::Failed);
        assert_eq!(settings(&offline).failure, OFFLINE);
        assert!(!offline.want_settings(), "nothing is read while offline");
    }

    #[test]
    fn the_read_is_asked_once_per_connection_and_again_only_after_a_failure() {
        let mut client = client_with(&seed::Seed::new("local").events());
        assert!(client.want_settings());
        assert!(!client.want_settings(), "a read is out");
        client.settings_not_requested();
        assert!(
            client.want_settings(),
            "a read that was not queued is asked again"
        );
        client.accept(&Event::Settings(Err(ClientError::Disconnected)));
        assert!(!client.want_settings(), "a failed read waits for Try again");
        assert!(client.retry_settings());
        assert!(client.want_settings());
        client.accept(&Event::Settings(Ok(seed::settings_reply())));
        assert!(
            !client.retry_settings(),
            "only a failed read is tried again"
        );
        assert!(!client.want_settings());
    }

    /// Values read before the machine went offline stay on view, read-only with the
    /// webview's offline reason and its status lane; a new connection reads them again
    /// instead of showing them as current.
    #[test]
    fn offline_values_say_so_and_a_new_connection_reads_them_again() {
        let demo = seed::demo();
        let mut client = client_with(&demo.events());
        assert_eq!(settings(&client).state, SettingsState::Ready);
        for event in demo.offline() {
            client.accept(&event);
        }
        let view = settings(&client);
        assert_eq!(view.state, SettingsState::Ready, "the values read stay");
        assert_eq!(view.read_only_reason, offline_reason("This computer"));
        assert_eq!(
            view.status,
            "This computer is offline, so settings are read-only. Nothing is queued."
        );
        assert!(!client.want_settings(), "nothing is read while offline");

        for event in &demo.events()[..1] {
            client.accept(event);
        }
        client.accept(&Event::MachineReadsStarted {
            new_connection: true,
        });
        assert_eq!(
            settings(&client).state,
            SettingsState::Loading,
            "not shown as current"
        );
        assert!(client.want_settings(), "read again on the new connection");
        assert!(!client.want_settings(), "once");
        client.accept(&Event::Settings(Ok(seed::settings_reply())));
        let view = settings(&client);
        assert_eq!(
            (view.state, view.status.as_str()),
            (SettingsState::Ready, "")
        );
        assert_eq!(view.read_only_reason, READ_ONLY);
    }
}
