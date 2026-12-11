use super::*;
use crate::platform::{self, NoticeChannel, Permission};
use android_activity::AndroidApp;
use slint::{Timer, TimerMode};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use workspace_client_core::{
    persist::storage::Storage,
    transport::{Moment, MomentInbox, MomentKind, MomentState, MomentTarget},
};

pub(crate) fn run(app: AndroidApp, reduced_motion: bool) -> Result<(), slint::PlatformError> {
    let dir = app.internal_data_path().map(|root| root.join("workspace"));
    slint::android::init(app.clone()).map_err(slint::PlatformError::SetPlatformError)?;
    let window = PhoneWindow::new()?;
    window
        .global::<PhoneTheme>()
        .set_reduced_motion(reduced_motion);
    let phone = create(&window, dir.clone(), dir.map(RemoteConfig::new));
    let notices = Rc::new(RefCell::new(Notifications::default()));
    phone.borrow_mut().notifications = Some(Rc::clone(&notices));
    window.on_toggle_notifications({
        let weak = window.as_weak();
        let phone = Rc::clone(&phone);
        let notices = Rc::clone(&notices);
        move || {
            let Some(window) = weak.upgrade() else { return };
            let mut phone = phone.borrow_mut();
            if let Some(registry) = &mut phone.registry {
                let on = !window.get_notifications();
                if registry
                    .prefs
                    .set(NOTIFICATIONS, &serde_json::json!(on))
                    .is_ok()
                {
                    window.set_notifications(on);
                    notices.borrow_mut().requested = false;
                } else {
                    window.set_notification_issue(
                        "The notification setting could not be saved.".into(),
                    );
                }
            }
        }
    });
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(32), {
        let weak = window.as_weak();
        let phone = Rc::clone(&phone);
        let notices = Rc::clone(&notices);
        let app = app.clone();
        let mut ticks = 0u8;
        move || {
            let Some(window) = weak.upgrade() else { return };
            let mut phone = phone.borrow_mut();
            phone.tick(&window);
            let mut notices = notices.borrow_mut();
            notices.drain(&app);
            ticks = ticks.wrapping_add(1);
            if ticks % 16 == 1 {
                notices.reconcile(&app, &window, &phone);
            }
        }
    });
    let result = window.run();
    timer.stop();
    phone.borrow_mut().close_selected();
    let _ = platform::stop_speech(&app);
    let _ = platform::stop_notifications(&app);
    result
}

#[derive(Default)]
pub(super) struct Notifications {
    active: bool,
    requested: bool,
    watches: BTreeMap<MachineId, Watch>,
}

#[derive(Default)]
struct Watch {
    inbox: Option<MomentInbox>,
    seen: Option<Vec<String>>,
    shown: BTreeMap<String, String>,
}

impl Notifications {
    fn reconcile(&mut self, app: &AndroidApp, ui: &PhoneWindow, phone: &Phone) {
        let wanted = ui.get_notifications() && !phone.machines.is_empty();
        let allowed = wanted && platform::notifications_allowed(app).unwrap_or(false);
        if allowed && !self.active {
            self.active = platform::start_notifications(app).is_ok();
        }
        if !allowed && self.active {
            self.active = false;
            let _ = platform::stop_notifications(app);
        }
        if wanted && !allowed && !self.requested {
            self.requested = true;
            if matches!(
                platform::permission_granted(app, Permission::PostNotifications),
                Ok(false)
            ) {
                let _ = platform::request_permission(app, Permission::PostNotifications);
            }
        }
        ui.set_notification_issue(if wanted && !allowed {
            "Android is blocking this app's notifications.".into()
        } else if wanted && !self.active {
            "Phone notifications could not start.".into()
        } else {
            "".into()
        });
        let Some(registry) = &phone.registry else {
            self.watches.clear();
            return;
        };
        self.watches.retain(|id, watch| {
            let keep = self.active && phone.machines.iter().any(|machine| &machine.id == id);
            if !keep {
                let _ = registry.controller.try_watch_moments(id.clone(), false);
                for tag in watch.shown.keys() {
                    let _ = platform::withdraw_notification(app, tag);
                }
            }
            keep
        });
        if self.active {
            for machine in &phone.machines {
                if !self.watches.contains_key(&machine.id)
                    && registry
                        .controller
                        .try_watch_moments(machine.id.clone(), true)
                        .is_ok()
                {
                    let key = seen_key(&machine.id);
                    let seen = registry
                        .prefs
                        .storage
                        .get(&key)
                        .ok()
                        .flatten()
                        .and_then(|value| serde_json::from_str::<Vec<String>>(&value).ok());
                    self.watches.insert(
                        machine.id.clone(),
                        Watch {
                            seen,
                            ..Watch::default()
                        },
                    );
                }
            }
        }
    }

    pub(super) fn ready(&mut self, machine: MachineId, inbox: MomentInbox) {
        if let Some(watch) = self.watches.get_mut(&machine) {
            watch.inbox = Some(inbox);
        }
    }

    fn drain(&mut self, app: &AndroidApp) {
        for (machine, watch) in &mut self.watches {
            for _ in 0..8 {
                let snapshot = match watch.inbox.as_mut().map(MomentInbox::try_recv) {
                    Some(Ok(MomentState::Snapshot(snapshot))) => snapshot,
                    Some(Ok(_)) => continue,
                    _ => break,
                };
                watch.snapshot(app, machine, snapshot);
            }
        }
    }
}

fn seen_key(machine: &MachineId) -> String {
    format!("native-notified:{}", machine.as_str())
}

impl Watch {
    fn snapshot(&mut self, app: &AndroidApp, machine: &MachineId, snapshot: Vec<Moment>) {
        let priming = self.seen.is_none();
        let seen = self.seen.get_or_insert_with(Vec::new);
        let mut keep = BTreeSet::new();
        for moment in snapshot {
            let (project, kind, object) = match &moment.target {
                MomentTarget::Question { project, task, .. }
                | MomentTarget::Result { project, task }
                | MomentTarget::Task { project, task } => (project, "task", task),
                MomentTarget::Planning {
                    project, sprint, ..
                }
                | MomentTarget::Sprint { project, sprint } => (project, "sprint", sprint),
            };
            let tag = serde_json::json!([machine.as_str(), project, kind, object]).to_string();
            keep.insert(tag.clone());
            if !seen.contains(&moment.fingerprint) {
                let (channel, body) = match moment.kind {
                    MomentKind::Question
                    | MomentKind::Stop
                    | MomentKind::Access
                    | MomentKind::Planning => (NoticeChannel::Answer, "Needs your answer"),
                    MomentKind::Result => (NoticeChannel::Done, "Result ready"),
                    MomentKind::Failed | MomentKind::Paused | MomentKind::Stalled => {
                        (NoticeChannel::Failure, "Needs your attention")
                    }
                };
                if !priming {
                    if !matches!(
                        platform::post_notification(app, channel, &tag, &moment.title, body),
                        Ok(true)
                    ) {
                        continue;
                    }
                    self.shown.insert(tag, moment.fingerprint.clone());
                }
                seen.push(moment.fingerprint);
            }
        }
        self.shown.retain(|tag, _| {
            let retained = keep.contains(tag);
            if !retained {
                let _ = platform::withdraw_notification(app, tag);
            }
            retained
        });
        if seen.len() > 500 {
            seen.drain(..seen.len() - 500);
        }
        if let Some(root) = app.internal_data_path() {
            if let Ok(mut storage) = FileStorage::new(root.join("workspace/preferences")) {
                let _ = storage.set(&seen_key(machine), &serde_json::json!(seen).to_string());
            }
        }
    }
}
