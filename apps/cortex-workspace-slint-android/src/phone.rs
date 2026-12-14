//! Native phone navigation. The pair registry owns the selected transport;
//! closing or replacing it discards outstanding replies along with its inbox.
use std::{
    cell::RefCell,
    collections::VecDeque,
    io,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use workspace_client_core::{
    client::{ClientEvent, ClientReply, ClientRequest, InboxError, RequestId, WorkspaceClient},
    model::{
        ConnectionInfo, ConnectionState, Machine, MachineId, MachineKind, ProjectKey, ReadIdentity,
        ReadScope, StoreInput,
    },
    persist::{prefs::Preferences, storage::FileStorage},
    store::{
        selectors::home_view, ColumnId, StoreEffect, WorkspaceIndex, WorkspaceStore, PUSH_GAP_MS,
    },
    transport::{
        PairingController, PairingEvent, PairingId, PairingInbox, PairingState, RemoteConfig,
        RemoteMachineState, RemoteSession,
    },
    views::phone_words::{machine_refusal, remote_line, remote_state, PhoneState, UPDATE_NEEDED},
};

slint::include_modules!();

const ACTIVE: &str = "cw.ws.machine";
const NOTIFICATIONS: &str = "cw.ws.notifications";
const INVALID_LINK: &str =
    "This is not a pairing link. Copy the whole link from the computer; it starts with cortex-pair:";
const START_ERROR: &str = "The phone's paired machines could not be opened.";
const HOME_ERROR: &str = "Projects could not be read. Try again.";
const RETRY_ERROR: &str = "The request could not be started. Try again.";

fn rows<T: Clone + 'static>(values: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(values.into_iter().collect::<Vec<_>>()))
}

#[derive(Default)]
struct Navigation {
    root: Screen,
    settings: bool,
    drawer: bool,
    sheet: bool,
    pairing: Vec<Screen>,
}

impl Navigation {
    fn screen(&self) -> Screen {
        self.pairing.last().copied().unwrap_or(if self.settings {
            Screen::Settings
        } else {
            self.root
        })
    }

    fn can_back(&self) -> bool {
        self.sheet || !self.pairing.is_empty() || self.settings || self.drawer
    }

    fn replace_pairing(&mut self, step: Screen) {
        if let Some(top) = self.pairing.last_mut() {
            *top = step;
        } else {
            self.pairing.push(step);
        }
    }

    fn done(&mut self) {
        self.pairing.clear();
        self.settings = false;
        self.drawer = false;
        self.sheet = false;
    }
}

struct Registry {
    controller: PairingController,
    inbox: PairingInbox,
    prefs: Preferences<FileStorage>,
    // Do not write to disk again on connection-state-only updates.
    saved: Option<MachineId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind {
    Registry,
    Board,
}

struct Home {
    session: RemoteSession,
    generation: Option<u64>,
    connection: Option<ConnectionInfo>,
    store: WorkspaceStore,
    index: WorkspaceIndex,
    pending: Option<(RequestId, ReadKind)>,
    subscribed: bool,
    refresh_after: Option<Instant>,
    remaining: VecDeque<ProjectKey>,
    confirmed: bool,
    board_failed: bool,
    attention_ready: bool,
    last_read: Option<chrono::DateTime<chrono::Local>>,
}

impl Home {
    fn new(session: RemoteSession) -> Self {
        Self {
            session,
            generation: None,
            connection: None,
            store: WorkspaceStore::default(),
            index: WorkspaceIndex::default(),
            pending: None,
            subscribed: false,
            refresh_after: None,
            remaining: VecDeque::new(),
            confirmed: false,
            board_failed: false,
            attention_ready: false,
            last_read: None,
        }
    }

    fn connected(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|info| info.state == ConnectionState::Connected)
    }

    fn fetch(&mut self, window: &PhoneWindow) {
        if !self.connected() || self.pending.is_some() {
            return;
        }
        self.board_failed = false;
        self.refresh_after = None;
        self.remaining.clear();
        window.set_issue("".into());
        self.submit(
            window,
            ReadKind::Registry,
            ClientRequest::Projects {
                machine: self.session.machine.clone(),
            },
        );
    }

    fn submit(&mut self, window: &PhoneWindow, kind: ReadKind, request: ClientRequest) {
        match self.session.client.try_submit(request) {
            Ok(id) => {
                self.pending = Some((id, kind));
                window.set_loading(true);
            }
            Err(_) => {
                self.remaining.clear();
                window.set_loading(false);
                window.set_issue(HOME_ERROR.into());
            }
        }
    }

    fn next_board(&mut self, window: &PhoneWindow) {
        if let Some(project) = self.remaining.pop_front() {
            self.submit(window, ReadKind::Board, ClientRequest::Board { project });
        } else {
            self.attention_ready = !self.board_failed && self.refresh_after.is_none();
            window.set_attention_ready(self.attention_ready);
            window.set_loading(false);
        }
    }

    fn publish(&mut self, window: &PhoneWindow) {
        self.index.reconcile(self.store.snapshot());
        let view = home_view(&self.index, &self.session.machine);
        window.set_confirmed(self.confirmed);
        window.set_attention_ready(self.attention_ready);
        window.set_projects(rows(view.projects.iter().map(|summary| {
            let at = summary
                .at
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|at| at.with_timezone(&chrono::Local));
            let mut activity = [
                (ColumnId::Work, "working"),
                (ColumnId::Needs, "needs you"),
                (ColumnId::Review, "review"),
            ]
            .into_iter()
            .filter_map(|(column, label)| {
                let count = *summary.counts.get(&column)?;
                (count > 0).then(|| format!("{count} {label}"))
            })
            .collect::<Vec<_>>();
            if let Some(at) = at {
                activity.push(at.format("%H:%M").to_string());
            }
            ProjectRow {
                name: summary.project.name.as_str().into(),
                activity: activity.join(" · ").into(),
            }
        })));
        window.set_attention(rows(view.attention.into_iter().take(12).map(|row| {
            SharedString::from(format!("{} · {}\n{}", row.kind, row.ask, row.where_))
        })));
    }

    fn event(&mut self, window: &PhoneWindow, event: ClientEvent) -> bool {
        match event {
            ClientEvent::Connection {
                generation, info, ..
            } => {
                let was_connected = self.connected() && self.generation == Some(generation);
                self.generation = Some(generation);
                self.connection = Some(info.clone());
                let machine = &self.session.machine;
                if self.store.snapshot().machines.get(machine).is_none() {
                    let _ = self.store.apply(StoreInput::Machine {
                        read: ReadIdentity {
                            scope: ReadScope::Machine(machine.clone()),
                            connection_generation: generation,
                            order: 0,
                            service_generation: None,
                            version: None,
                            high_watermark: None,
                        },
                        machine: Box::new(Machine {
                            id: machine.clone(),
                            name: String::new(),
                            kind: MachineKind::Remote,
                            connection: info,
                            capabilities: None,
                            facts: None,
                        }),
                    });
                } else {
                    self.store.set_connection(machine, generation, info);
                }
                if !self.connected() || !was_connected {
                    self.pending = None;
                    self.refresh_after = None;
                    self.remaining.clear();
                    self.attention_ready = false;
                    window.set_loading(
                        !self.confirmed
                            && self
                                .connection
                                .as_ref()
                                .is_some_and(|info| info.state == ConnectionState::Connecting),
                    );
                    if self.connected() {
                        self.fetch(window);
                    }
                }
                true
            }
            ClientEvent::Reply {
                request,
                read,
                result,
            } => {
                if self.generation != Some(read.connection_generation) {
                    return false;
                }
                let Some((id, kind)) = self.pending else {
                    return false;
                };
                if request != id {
                    return false;
                }
                self.pending = None;
                match (kind, result) {
                    (ReadKind::Registry, Ok(ClientReply::Projects(projects))) => {
                        let keys = projects
                            .iter()
                            .map(|project| ProjectKey {
                                machine_id: project.machine_id.clone(),
                                project_id: project.id.clone(),
                            })
                            .collect();
                        if self.store.apply_registry(&read, projects).is_ok() {
                            if !self.subscribed {
                                self.subscribed = self
                                    .session
                                    .client
                                    .try_submit(ClientRequest::Subscribe {
                                        scope: ReadScope::Machine(self.session.machine.clone()),
                                    })
                                    .is_ok();
                                if !self.subscribed {
                                    window.set_issue(HOME_ERROR.into());
                                }
                            }
                            self.confirmed = true;
                            self.last_read = Some(chrono::Local::now());
                            self.remaining = keys;
                            self.next_board(window);
                        } else {
                            window.set_issue(HOME_ERROR.into());
                            window.set_loading(false);
                        }
                    }
                    (ReadKind::Registry, _) => {
                        window.set_issue(HOME_ERROR.into());
                        window.set_loading(false);
                    }
                    (ReadKind::Board, result) => {
                        let accepted = match result {
                            Ok(ClientReply::Store(input)) => self.store.apply(*input).is_ok(),
                            _ => false,
                        };
                        if !accepted {
                            self.board_failed = true;
                        }
                        self.next_board(window);
                    }
                }
                true
            }
            ClientEvent::Subscription { input, .. } if self.connected() => {
                match self.store.apply_board_push(*input) {
                    Ok(changes)
                        if !changes
                            .effects
                            .iter()
                            .any(|effect| matches!(effect, StoreEffect::Refresh { .. })) =>
                    {
                        return changes.rows_changed();
                    }
                    _ => {}
                }
                // A missing frame or an invalidation can arrive during an earlier
                // read. Remember one trailing refresh until that read drains.
                self.refresh_after
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(PUSH_GAP_MS));
                self.attention_ready = false;
                true
            }
            _ => false,
        }
    }
}

pub(crate) struct Phone {
    directory: Option<PathBuf>,
    config: Option<RemoteConfig>,
    registry: Option<Registry>,
    nav: Navigation,
    machines: Vec<RemoteMachineState>,
    home: Option<Home>,
    attempt: Option<PairingId>,
    #[cfg(target_os = "android")]
    notifications: Option<Rc<RefCell<android::Notifications>>>,
}

impl Phone {
    fn start(&mut self, window: &PhoneWindow) {
        self.nav = Navigation::default();
        self.home = None;
        self.machines.clear();
        self.registry = self.open_registry().ok();
        window.set_phone_message("".into());
        if self.registry.is_none() {
            self.nav.root = Screen::Unavailable;
            window.set_phone_message(START_ERROR.into());
        }
        self.render(window);
    }

    fn open_registry(&self) -> io::Result<Registry> {
        let missing = || io::Error::other("Private app storage is unavailable");
        let prefs = Preferences::new(FileStorage::new(
            self.directory
                .as_ref()
                .ok_or_else(missing)?
                .join("preferences"),
        )?);
        let saved = prefs
            .get(ACTIVE)
            .as_str()
            .filter(|id| !id.is_empty())
            .map(MachineId::from);
        let (controller, inbox) = PairingController::start(
            self.config.clone().ok_or_else(missing)?,
            "Android phone".into(),
            saved.clone(),
        )?;
        Ok(Registry {
            controller,
            inbox,
            prefs,
            saved,
        })
    }

    fn render(&self, window: &PhoneWindow) {
        window.set_can_back(self.nav.can_back());
        window.set_screen(self.nav.screen());
        window.set_drawer(self.nav.drawer);
        window.set_sheet(self.nav.sheet);
    }

    fn update_machines(&self, window: &PhoneWindow) {
        let now = chrono::Local::now();
        let id = self.home.as_ref().map(|home| &home.session.machine);
        let active = self.machines.iter().find(|machine| Some(&machine.id) == id);
        window.set_machines(rows(self.machines.iter().map(|machine| {
            let selected = Some(&machine.id) == id;
            let mut current = machine.clone();
            if selected {
                if let Some(info) = self.home.as_ref().and_then(|home| home.connection.clone()) {
                    current.connection = info;
                }
            }
            MachineRow {
                id: machine.id.as_str().into(),
                name: machine.name.as_str().into(),
                line: remote_line(&current, &now).text.into(),
                refusal: machine_refusal(remote_state(&current))
                    .unwrap_or_default()
                    .into(),
                active: selected,
            }
        })));
        if let (Some(home), Some(machine)) = (&self.home, active) {
            let mut current = machine.clone();
            if let Some(info) = &home.connection {
                current.connection = info.clone();
            }
            let state = remote_state(&current);
            let banner = if let Some(refusal) = machine_refusal(state) {
                refusal.to_owned()
            } else if state == PhoneState::Offline
                || (home.confirmed && state == PhoneState::Connecting)
            {
                let mut line = format!("Reconnecting to {}…", machine.name);
                if let Some(at) = &home.last_read {
                    line.push_str(&format!(" Shown as of {}.", at.format("%H:%M")));
                }
                line
            } else {
                String::new()
            };
            window.set_offline(banner.into());
            window.set_can_retry(state != PhoneState::Rejected);
            if self.nav.pairing.is_empty() {
                window.set_machine_name(machine.name.as_str().into());
            }
        }
    }

    fn select(&mut self, window: &PhoneWindow, id: MachineId) {
        let selected = self
            .home
            .as_ref()
            .is_some_and(|home| home.session.machine == id);
        if !selected
            && !self
                .registry
                .as_ref()
                .is_some_and(|registry| registry.controller.try_select(id).is_ok())
        {
            window.set_phone_message(RETRY_ERROR.into());
            return;
        }
        self.nav.done();
        self.render(window);
    }

    fn back(&mut self, window: &PhoneWindow) {
        if self.nav.sheet {
            self.nav.sheet = false;
        } else if !self.nav.pairing.is_empty() {
            if let Some(id) = self.attempt {
                if !self
                    .registry
                    .as_ref()
                    .is_some_and(|reg| reg.controller.try_cancel(id).is_ok())
                {
                    window.set_pairing_message(RETRY_ERROR.into());
                    return;
                }
                self.attempt = None;
            }
            self.nav.pairing.pop();
            window.set_link("".into());
            window.set_draft_name("".into());
            window.set_fingerprint("".into());
            window.set_waiting(false);
            window.set_pairing_message("".into());
            self.update_machines(window);
        } else if self.nav.settings {
            self.nav.settings = false;
        } else {
            self.nav.drawer = false;
        }
        self.render(window);
    }

    fn begin(&mut self, window: &PhoneWindow, link: &str) {
        if self.nav.screen() != Screen::Paste || self.attempt.is_some() {
            return;
        }
        let link = link.trim();
        if link.is_empty() {
            return;
        }
        if !link.starts_with("cortex-pair:") || link.len() > 8192 {
            window.set_pairing_message(INVALID_LINK.into());
            return;
        }
        match self
            .registry
            .as_ref()
            .and_then(|reg| reg.controller.try_begin(link.into()).ok())
        {
            Some(id) => {
                self.attempt = Some(id);
                self.nav.replace_pairing(Screen::Opening);
                window.set_link("".into());
                window.set_pairing_message("".into());
                self.render(window);
            }
            None => window.set_pairing_message(RETRY_ERROR.into()),
        }
    }

    fn compare(&self, window: &PhoneWindow, name: &str) {
        if self.nav.screen() != Screen::Compare || window.get_waiting() {
            return;
        }
        if let (Some(id), Some(registry)) = (self.attempt, &self.registry) {
            if registry
                .controller
                .try_confirm(id, name.trim().into())
                .is_ok()
            {
                window.set_waiting(true);
            } else {
                window.set_pairing_message(RETRY_ERROR.into());
            }
        }
    }

    fn event(&mut self, window: &PhoneWindow, event: PairingEvent) {
        match event {
            PairingEvent::Attempt { id, result } if self.attempt == Some(id) => match result {
                Ok(PairingState::Connecting | PairingState::WaitingForOwner) => {}
                Ok(PairingState::CompareFingerprint {
                    machine_name,
                    fingerprint,
                }) => {
                    window.set_machine_name(machine_name.as_str().into());
                    window.set_draft_name(machine_name.into());
                    window.set_fingerprint(fingerprint.into());
                    self.nav.replace_pairing(Screen::Compare);
                }
                Ok(PairingState::Paired(machine)) => {
                    self.attempt = None;
                    window.set_waiting(false);
                    window.set_fingerprint("".into());
                    window.set_draft_name("".into());
                    // The initial pair is selected by the controller; explicitly switch
                    // when adding a different machine to an existing registry.
                    if self.home.is_some() {
                        self.select(window, machine.id);
                    } else {
                        self.nav.done();
                    }
                }
                Ok(PairingState::Cancelled) => {
                    self.attempt = None;
                    self.back(window);
                }
                Err(error) => {
                    self.attempt = None;
                    window.set_waiting(false);
                    window.set_fingerprint("".into());
                    window.set_draft_name("".into());
                    window.set_pairing_message(pair_words(error.code).into());
                    self.nav.replace_pairing(Screen::Failed);
                }
            },
            PairingEvent::Selected(session) => {
                self.home = session.map(Home::new);
                window.set_projects(rows([]));
                window.set_attention(rows([]));
                window.set_confirmed(false);
                window.set_attention_ready(false);
                window.set_loading(self.home.is_some());
                window.set_issue("".into());
                window.set_offline("".into());
                if self.home.is_some() {
                    self.nav.root = Screen::Home;
                }
            }
            PairingEvent::Machines { active, machines } => {
                if let Some(reg) = &mut self.registry {
                    if reg.saved != active {
                        let value =
                            serde_json::json!(active.as_ref().map_or("", MachineId::as_str));
                        if reg.prefs.set(ACTIVE, &value).is_ok() {
                            reg.saved = active;
                        } else {
                            window.set_phone_message(
                                "The selected machine could not be saved.".into(),
                            );
                        }
                    }
                    window
                        .set_notifications(reg.prefs.get(NOTIFICATIONS).as_bool().unwrap_or(true));
                }
                self.nav.root = if self.home.is_some() {
                    Screen::Home
                } else if machines.is_empty() {
                    Screen::Connect
                } else {
                    Screen::Machines
                };
                self.machines = machines;
                self.update_machines(window);
            }
            #[cfg(target_os = "android")]
            PairingEvent::Moments { machine, inbox } => {
                if let Some(notifications) = &self.notifications {
                    notifications.borrow_mut().ready(machine, inbox);
                }
            }
            PairingEvent::Error(_) => window.set_phone_message(RETRY_ERROR.into()),
            _ => {}
        }
        self.render(window);
    }

    fn tick(&mut self, window: &PhoneWindow) {
        for _ in 0..24 {
            let Some(registry) = &mut self.registry else {
                break;
            };
            match registry.inbox.try_recv() {
                Ok(event) => self.event(window, event),
                Err(InboxError::Empty) => break,
                Err(InboxError::Closed) => {
                    self.registry = None;
                    self.home = None;
                    self.attempt = None;
                    self.nav.done();
                    self.nav.root = Screen::Unavailable;
                    window.set_link("".into());
                    window.set_draft_name("".into());
                    window.set_fingerprint("".into());
                    window.set_phone_message(START_ERROR.into());
                    self.render(window);
                    break;
                }
            }
        }
        if let Some(home) = &mut self.home {
            let mut changed = false;
            for _ in 0..16 {
                match home.session.inbox.try_recv() {
                    Ok(event) => changed |= home.event(window, event),
                    Err(InboxError::Empty) => break,
                    Err(InboxError::Closed) => {
                        if home.connection.take().is_some() {
                            home.pending = None;
                            window.set_loading(false);
                            window.set_issue(HOME_ERROR.into());
                            changed = true;
                        }
                        break;
                    }
                }
            }
            if changed {
                home.publish(window);
            }
            if home.refresh_after.is_some_and(|at| Instant::now() >= at) {
                home.fetch(window);
            }
            if changed {
                self.update_machines(window);
            }
        }
    }

    fn close_selected(&mut self) {
        if let Some(home) = self.home.take() {
            home.session.client.close();
        }
    }

    fn retry(&mut self, window: &PhoneWindow) {
        if self.nav.root == Screen::Unavailable {
            self.start(window);
        } else if let Some(home) = &mut self.home {
            if home.connected() {
                home.fetch(window);
            } else {
                // Probe the same connection without clearing the last confirmed Home.
                let id = home.session.machine.clone();
                if !self
                    .registry
                    .as_ref()
                    .is_some_and(|reg| reg.controller.try_retry(id).is_ok())
                {
                    window.set_issue(RETRY_ERROR.into());
                }
            }
        }
    }
}

fn pair_words(code: &str) -> &'static str {
    match code {
        "invalid_link" => INVALID_LINK,
        "unsupported_pairing_link_version" => "This pairing link was made by an incompatible version. Update the app or the computer so both match.",
        "remote_incompatible_version" => UPDATE_NEEDED,
        "unreachable" => "The computer could not be reached. Check that it is on, that the desktop app is running, and that both are online.",
        "expired" => "This pairing link has expired. Make a new one on the computer, in Settings, Remote access.",
        "refused" => "The computer refused this pairing link. Make a new one on the computer and try again.",
        "denied" => "The computer denied this phone. Nothing was paired.",
        _ => "Pairing did not finish. Nothing was paired.",
    }
}

type PhoneStateHandle = Rc<RefCell<Phone>>;

fn bind(window: &PhoneWindow, phone: &PhoneStateHandle) {
    macro_rules! callback {
        ($name:ident, |$state:ident, $ui:ident $(, $arg:ident)*| $body:block) => {{
            let weak = window.as_weak();
            let phone = Rc::clone(phone);
            window.$name(move |$($arg),*| {
                if let Some($ui) = weak.upgrade() {
                    let mut state = phone.borrow_mut();
                    let $state = &mut *state;
                    $body
                }
            });
        }};
    }
    callback!(on_back, |state, ui| {
        state.back(&ui);
    });
    callback!(on_pair, |state, ui, link| {
        state.begin(&ui, &link);
    });
    callback!(on_compare, |state, ui, name| {
        state.compare(&ui, &name);
    });
    callback!(on_select, |state, ui, id| {
        state.select(&ui, MachineId::from(id.as_str()));
    });
    callback!(on_retry, |state, ui| {
        state.retry(&ui);
    });
    callback!(on_camera, |state, ui| {
        state.nav.replace_pairing(Screen::Camera);
        ui.set_pairing_message("No camera is available. Paste the pairing link instead.".into());
        state.render(&ui);
    });
    callback!(on_paste, |state, ui| {
        state.nav.replace_pairing(Screen::Paste);
        ui.set_link("".into());
        ui.set_pairing_message("".into());
        state.render(&ui);
    });
    callback!(on_add, |state, ui| {
        state.nav.sheet = false;
        state.nav.drawer = false;
        state.nav.pairing.push(Screen::Connect);
        ui.set_pairing_message("".into());
        state.render(&ui);
    });
    callback!(on_open_machines, |state, ui| {
        state.nav.sheet = true;
        state.render(&ui);
    });
    callback!(on_open_menu, |state, ui| {
        state.nav.drawer = true;
        state.render(&ui);
    });
    callback!(on_settings, |state, ui| {
        state.nav.sheet = false;
        state.nav.drawer = false;
        state.nav.settings = true;
        state.render(&ui);
    });
}

fn create(
    window: &PhoneWindow,
    directory: Option<PathBuf>,
    config: Option<RemoteConfig>,
) -> PhoneStateHandle {
    let phone = Rc::new(RefCell::new(Phone {
        directory,
        config,
        registry: None,
        nav: Navigation::default(),
        machines: Vec::new(),
        home: None,
        attempt: None,
        #[cfg(target_os = "android")]
        notifications: None,
    }));
    bind(window, &phone);
    phone.borrow_mut().start(window);
    phone
}

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub(crate) use android::run;

#[cfg(test)]
mod tests;
