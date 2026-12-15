//! The desktop shell: the Slint `ShellWindow` (crates/workspace-slint-ui/ui/shell)
//! bound to the workspace tabs ([`nav::Navigator`]), the presentation rules
//! ([`view`], [`sidebar`], [`startup`]) and the client state the background bootstrap
//! reports ([`client::ClientIndex`]).
//!
//! Construct it with [`Shell::new`] and a [`ShellOptions`]; the window is not shown.
//! Tests, screenshots and the app use the same entry point: pick the size, theme and
//! frame in the options, give it storage ([`ShellStorage::memory`] or
//! [`ShellStorage::files`]) and feed client state with [`Shell::accept`] (the
//! bootstrap's events, or [`seed::Seed::events`]) or, for the frame alone,
//! [`Shell::set_machine`].
//!
//! States for screenshots: the startup screen (`ShellOptions::startup` with no
//! events, or [`Shell::set_waited`]), the loading sidebar (connected, boards not read),
//! the empty first run (a seed without projects), the offline workspace
//! ([`seed::Seed::offline`]), a failed first read (`Event::RequestFailed` before the
//! machine reads finish) and Not found ([`Shell::open_href`] with an unknown address).

pub mod board;
pub mod client;
pub mod conversation;
pub mod home;
pub mod nav;
pub mod seed;
pub mod settings;
pub mod sidebar;
pub mod startup;
pub mod view;

use self::{
    client::{unseen_key, ClientIndex},
    nav::{Navigator, TabLayout},
    sidebar::{SideItem, SideKind, SidebarPrefs, SidebarView},
    startup::{StartupView, Waited},
    view::{MachineView, PageKind},
};
use serde_json::json;
use slint::{
    ComponentHandle, LogicalSize, Model, ModelRc, SharedString, Timer, TimerMode, VecModel,
};
use std::{
    cell::RefCell,
    collections::HashSet,
    io,
    path::Path,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use workspace_client_core::{
    bootstrap::Event,
    client::SubscriptionId,
    model::{ExecutionKey, ProjectKey, SprintKey},
    nav::{
        router::{Route, Scope},
        tabs::tab_title,
    },
    persist::{
        prefs::{Preferences, SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN},
        storage::{FileStorage, MemoryStorage, Storage},
    },
    store::{selectors::sprint_title, unseen::VisibleRow},
    views::task_actions::task_route,
};
use workspace_slint_ui::{
    kit::motion::MotionListModel, BoardCard, ConvItem, ConvState, HomeNeed, HomeProject, KitHost,
    KitPane, KitTab, ShellBand, ShellFact, ShellKv, ShellNavItem, ShellPage, ShellSideKind,
    ShellSideRow, ShellStartupState, ShellWindow,
};

/// Replaces a list model's rows, updating them in place when the count is unchanged so
/// the rows keep their elements (and keyboard focus) across a refresh.
fn sync_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (index, row) in rows.into_iter().enumerate() {
        if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
}

/// Reconciles a keyed list model with `rows`, both listed in the same stable order: rows
/// whose key left are removed, new keys are inserted at their place and the surviving
/// rows are updated in place. Each surviving row keeps its element, so a Board card
/// keeps crossing when the same refresh also adds or removes other cards. Survivors
/// listed in another order are placed afresh.
fn sync_keyed_rows<T: Clone + PartialEq + 'static>(
    model: &VecModel<T>,
    rows: Vec<T>,
    key: impl Fn(&T) -> SharedString,
) {
    let wanted: HashSet<SharedString> = rows.iter().map(&key).collect();
    for index in (0..model.row_count()).rev() {
        if model
            .row_data(index)
            .is_some_and(|row| !wanted.contains(&key(&row)))
        {
            model.remove(index);
        }
    }
    let surviving: Vec<SharedString> = model.iter().map(|row| key(&row)).collect();
    let kept: HashSet<&SharedString> = surviving.iter().collect();
    let order: Vec<SharedString> = rows
        .iter()
        .map(&key)
        .filter(|row| kept.contains(row))
        .collect();
    if surviving != order {
        model.set_vec(rows);
        return;
    }
    for (index, row) in rows.into_iter().enumerate() {
        match model.row_data(index) {
            Some(have) if key(&have) == key(&row) => {
                if have != row {
                    model.set_row_data(index, row);
                }
            }
            _ => model.insert(index, row),
        }
    }
}

/// The preference that remembers the sidebar width (prefs.ts, 220 to 360 px, 272 default).
pub const SIDEBAR_WIDTH_KEY: &str = "cw.ws.sidebarWidth";
/// The owner's Inspector choice (prefs.ts `inspectorHidden`; absent until the first press).
pub const INSPECTOR_HIDDEN_KEY: &str = "cw.ws.inspectorHidden";

/// A storage behind a box, so one `Preferences` type serves files and memory.
pub struct DynStorage(pub Box<dyn Storage>);

impl Storage for DynStorage {
    fn get(&self, key: &str) -> io::Result<Option<String>> {
        self.0.get(key)
    }
    fn set(&mut self, key: &str, value: &str) -> io::Result<()> {
        self.0.set(key, value)
    }
    fn remove(&mut self, key: &str) -> io::Result<()> {
        self.0.remove(key)
    }
    fn keys(&self) -> io::Result<Vec<String>> {
        self.0.keys()
    }
    fn compare_set(&mut self, key: &str, expected: Option<&str>, value: &str) -> io::Result<bool> {
        self.0.compare_set(key, expected, value)
    }
}

/// One storage shared by the tab history and the seen marks (both device-local state).
#[derive(Clone)]
pub struct SharedStorage(Rc<RefCell<Box<dyn Storage>>>);

impl Storage for SharedStorage {
    fn get(&self, key: &str) -> io::Result<Option<String>> {
        self.0.borrow().get(key)
    }
    fn set(&mut self, key: &str, value: &str) -> io::Result<()> {
        self.0.borrow_mut().set(key, value)
    }
    fn remove(&mut self, key: &str) -> io::Result<()> {
        self.0.borrow_mut().remove(key)
    }
    fn keys(&self) -> io::Result<Vec<String>> {
        self.0.borrow().keys()
    }
    fn compare_set(&mut self, key: &str, expected: Option<&str>, value: &str) -> io::Result<bool> {
        self.0.borrow_mut().compare_set(key, expected, value)
    }
}

/// Where the shell keeps its device-local state: the tab history and seen marks
/// (`state`) and the user's preferences (`prefs`), the same directories the client
/// bootstrap uses.
pub struct ShellStorage {
    pub state: Box<dyn Storage>,
    pub prefs: Box<dyn Storage>,
}

impl ShellStorage {
    pub fn memory() -> Self {
        Self {
            state: Box::new(MemoryStorage::default()),
            prefs: Box::new(MemoryStorage::default()),
        }
    }

    /// The private `state` and `prefs` directories under the client data directory.
    pub fn files(data_dir: &Path) -> io::Result<Self> {
        Ok(Self {
            state: Box::new(FileStorage::new(data_dir.join("state"))?),
            prefs: Box::new(FileStorage::new(data_dir.join("prefs"))?),
        })
    }
}

/// How the shell window starts.
#[derive(Clone, Debug)]
pub struct ShellOptions {
    /// The client's own title band instead of the system frame.
    pub frameless: bool,
    pub dark: bool,
    /// Logical window size; None leaves the window's preferred 1280 x 800.
    pub size: Option<(f32, f32)>,
    /// The machine whose addresses the shell opens ("local" for this computer).
    pub machine: String,
    /// A touch device: the touch layout at every width (the phone frame uses it anyway).
    pub touch: bool,
    /// Show the startup screen until the client's first coherent read (startup.tsx).
    /// False builds the frame at once (frame-only tests and screenshots).
    pub startup: bool,
}

impl Default for ShellOptions {
    fn default() -> Self {
        Self {
            frameless: true,
            dark: true,
            size: None,
            machine: "local".into(),
            touch: false,
            startup: true,
        }
    }
}

/// The window operations the title band asks for. The app uses the real window
/// ([`SystemWindow`]); tests record the requests.
pub trait WindowOps {
    fn minimize(&self, window: &ShellWindow);
    /// Returns whether the window is maximized afterwards.
    fn toggle_maximize(&self, window: &ShellWindow) -> bool;
    fn close(&self, window: &ShellWindow);
    fn drag(&self, window: &ShellWindow);
}

/// The real window: the winit window moves itself, minimize and maximize go through
/// Slint and Close ends the event loop.
pub struct SystemWindow;

impl WindowOps for SystemWindow {
    fn minimize(&self, window: &ShellWindow) {
        window.window().set_minimized(true);
    }

    fn toggle_maximize(&self, window: &ShellWindow) -> bool {
        let maximized = !window.window().is_maximized();
        window.window().set_maximized(maximized);
        maximized
    }

    fn close(&self, _window: &ShellWindow) {
        let _ = slint::quit_event_loop();
    }

    fn drag(&self, window: &ShellWindow) {
        use slint::winit_030::WinitWindowAccessor;
        // Without a winit window (another backend) there is nothing to move.
        let _ = window.window().with_winit_window(|w| w.drag_window());
    }
}

/// The live work of the tab on view (a screen's subscriptions, follows and timers).
///
/// Only the tab on view runs work: when a tab goes to the background (another tab is
/// selected, or it closes) the shell pauses it, and when it is shown again, or shows
/// another address, the shell resumes it with the address on view. A background tab
/// keeps its layout with the navigator meanwhile ([`nav::TabLayout`]).
pub trait TabWork {
    /// Tab `tab` is on view showing `route`: start what its page needs.
    fn resume(&self, tab: u64, route: &Route);
    /// Tab `tab` left the view (or its page changed): stop its live work.
    fn pause(&self, tab: u64);
}

/// No live work: the ported screens of the shell subscribe to nothing yet.
pub struct NoWork;

impl TabWork for NoWork {
    fn resume(&self, _: u64, _: &Route) {}
    fn pause(&self, _: u64) {}
}

type BoardRequest = Rc<dyn Fn(&ProjectKey) -> bool>;
type FollowRequest = Rc<dyn Fn(&ExecutionKey) -> bool>;
type PlanRequest = Rc<dyn Fn(u64, &ExecutionKey, Option<u64>) -> bool>;
type ReportRequest = Rc<dyn Fn(u64, &ExecutionKey, &str, Option<&str>) -> bool>;
type FrameRequest = Rc<dyn Fn(SubscriptionId) -> bool>;
type SettingsRequest = Rc<dyn Fn() -> bool>;

/// The Conversation page on view: its task and whether its first read had arrived.
struct OpenConversation {
    task: String,
    read: bool,
    /// Its history and the task's facts (its result) were both read and the page was
    /// placed for them.
    settled: bool,
}

struct PendingPlanReport {
    request: u64,
    execution: ExecutionKey,
    open_serial: i32,
    plan_epoch: u64,
}

struct State {
    nav: Navigator,
    prefs: Preferences<DynStorage>,
    store: SharedStorage,
    client: ClientIndex,
    sidebar: SidebarPrefs,
    side_items: Vec<SideItem>,
    machine: MachineView,
    ops: Rc<dyn WindowOps>,
    on_retry: Option<Rc<dyn Fn()>>,
    on_board: Option<BoardRequest>,
    on_follow: Option<FollowRequest>,
    on_plan: Option<PlanRequest>,
    on_report: Option<ReportRequest>,
    next_reader_request: u64,
    pending_plan_report: Option<PendingPlanReport>,
    on_frame: Option<FrameRequest>,
    on_settings: Option<SettingsRequest>,
    /// The settings read (and reachability) the Settings page shows now, so a redraw
    /// that changes neither keeps the page's controls, and their focus, as they are.
    settings_shown: Option<(client::SettingsRead, bool)>,
    /// The Conversation page's feed rows (set on the window once, updated in place).
    conv_items: Rc<MotionListModel<ConvItem>>,
    conv_open: Option<OpenConversation>,
    open_serial: i32,
    /// The Board page's cards (set on the window once; rows are updated in place so each
    /// card keeps its element and crosses between columns).
    board_cards: Rc<VecModel<BoardCard>>,
    board_motion: board::BoardMotion,
    /// The scope of the Board on view (`Some(None)` for every project).
    board_open: Option<Option<String>>,
    board_places: Vec<(String, usize, usize)>,
    board_focus_serial: i32,
    /// Home's lines (set on the window once, updated in place) and the addresses they
    /// open, while Home is on view.
    home_needs: Rc<VecModel<HomeNeed>>,
    home_projects: Rc<VecModel<HomeProject>>,
    home_open: Option<home::HomeModel>,
    work: Rc<dyn TabWork>,
    live: Option<(u64, String)>,
    saved_marks: Option<String>,
    framed: bool,
    waited: Waited,
    timers: Vec<Timer>,
}

/// The shell window and its view model. Cloning shares both.
pub struct Shell {
    window: ShellWindow,
    state: Rc<RefCell<State>>,
}

impl Clone for Shell {
    fn clone(&self) -> Self {
        Self {
            window: self.window.clone_strong(),
            state: self.state.clone(),
        }
    }
}

fn tab_id(id: &str) -> Option<u64> {
    id.parse().ok()
}

impl Shell {
    /// Builds the shell, applies the theme, size and remembered sidebar width before
    /// anything is shown, and wires the window's callbacks.
    pub fn new(options: ShellOptions, storage: ShellStorage) -> Self {
        let window = workspace_slint_ui::new_shell_window();
        window.apply_dark_theme(options.dark);
        window.set_frameless(options.frameless);
        window.set_touch_device(options.touch);
        if let Some((width, height)) = options.size {
            window.window().set_size(LogicalSize::new(width, height));
        }
        let prefs = Preferences::new(DynStorage(storage.prefs));
        let width = prefs
            .get(SIDEBAR_WIDTH_KEY)
            .as_f64()
            .unwrap_or(SIDEBAR_DEFAULT as f64)
            .clamp(SIDEBAR_MIN as f64, SIDEBAR_MAX as f64);
        window.set_sidebar_width(width as f32);
        // `cw.ws.inspectorHidden` (prefs.ts): the owner's Inspector choice; until there is
        // one the window shows the Inspector by its width.
        if let Some(hidden) = prefs.get(INSPECTOR_HIDDEN_KEY).as_bool() {
            window.set_inspector_chosen(true);
            window.set_inspector_open(!hidden);
        } else if options.size.is_some_and(|(width, _)| width >= 1440.) && !options.touch {
            // The first size is no resize: the Inspector is there from the first frame;
            // the window follows later widths itself.
            window.set_inspector_open(true);
        }
        let store = SharedStorage(Rc::new(RefCell::new(storage.state)));
        let marks = store.get(&unseen_key(&options.machine)).ok().flatten();
        let client = ClientIndex::new(&options.machine, marks.as_deref());
        let sidebar = SidebarPrefs::read(&prefs);
        let framed = !options.startup;
        window.set_framed(framed);
        let conv_items = Rc::new(MotionListModel::new(
            |item: &ConvItem| item.key.clone(),
            |item, motion| ConvItem {
                entering: motion.entering,
                leaving: motion.leaving,
                moved_from: motion.moved_from,
                ..item.clone()
            },
        ));
        window.set_conversation_items(ModelRc::from(conv_items.clone()));
        let board_cards = Rc::new(VecModel::<BoardCard>::default());
        window.set_board_cards(ModelRc::from(board_cards.clone()));
        let home_needs = Rc::new(VecModel::<HomeNeed>::default());
        window.set_home_needs(ModelRc::from(home_needs.clone()));
        let home_projects = Rc::new(VecModel::<HomeProject>::default());
        window.set_home_projects(ModelRc::from(home_projects.clone()));
        let state = Rc::new(RefCell::new(State {
            nav: Navigator::new(options.machine, Some(Box::new(store.clone()))),
            prefs,
            store,
            client,
            sidebar,
            side_items: Vec::new(),
            machine: MachineView::default(),
            ops: Rc::new(SystemWindow),
            on_retry: None,
            on_board: None,
            on_follow: None,
            on_plan: None,
            on_report: None,
            next_reader_request: 0,
            pending_plan_report: None,
            on_frame: None,
            on_settings: None,
            settings_shown: None,
            conv_items,
            conv_open: None,
            open_serial: 0,
            board_cards,
            board_motion: board::BoardMotion::default(),
            board_open: None,
            board_places: Vec::new(),
            board_focus_serial: 0,
            home_needs,
            home_projects,
            home_open: None,
            work: Rc::new(NoWork),
            live: None,
            saved_marks: marks,
            framed,
            waited: Waited::Briefly,
            timers: Vec::new(),
        }));
        let shell = Self { window, state };
        shell.wire();
        if !framed {
            shell.start_startup_timers();
        }
        shell.refresh();
        shell
    }

    pub fn window(&self) -> &ShellWindow {
        &self.window
    }

    /// Replaces the window operations (tests record them instead of moving a window).
    pub fn set_window_ops(&self, ops: Rc<dyn WindowOps>) {
        self.state.borrow_mut().ops = ops;
    }

    /// Replaces the tab work (the app's screens, or a test's recorder). The tab on view
    /// resumes with the new work.
    pub fn set_tab_work(&self, work: Rc<dyn TabWork>) {
        {
            let mut state = self.state.borrow_mut();
            if let Some((tab, _)) = state.live.take() {
                state.work.pause(tab);
            }
            state.work = work;
        }
        self.refresh();
    }

    /// The tab whose work runs now, with its address.
    pub fn live_tab(&self) -> Option<(u64, String)> {
        self.state.borrow().live.clone()
    }

    /// What Retry on the connection band and Try again on the startup screen do (the
    /// app restarts or refreshes the client).
    pub fn on_retry(&self, retry: impl Fn() + 'static) {
        self.state.borrow_mut().on_retry = Some(Rc::new(retry));
    }

    /// How the app reads a project's board. Returns false when the request could not
    /// be queued; the shell asks again with a later event.
    pub fn on_board_wanted(&self, read: impl Fn(&ProjectKey) -> bool + 'static) {
        self.state.borrow_mut().on_board = Some(Rc::new(read));
        self.request_boards();
    }

    /// How the app follows the history of the execution on view (`follow_execution`).
    /// Returns false when the request could not be queued; the shell asks again later.
    pub fn on_follow_wanted(&self, follow: impl Fn(&ExecutionKey) -> bool + 'static) {
        self.state.borrow_mut().on_follow = Some(Rc::new(follow));
        self.request_follow();
    }

    pub fn on_plan_wanted(&self, read: impl Fn(u64, &ExecutionKey, Option<u64>) -> bool + 'static) {
        self.state.borrow_mut().on_plan = Some(Rc::new(read));
    }

    pub fn on_report_wanted(
        &self,
        read: impl Fn(u64, &ExecutionKey, &str, Option<&str>) -> bool + 'static,
    ) {
        self.state.borrow_mut().on_report = Some(Rc::new(read));
    }

    fn current_execution(&self) -> Option<ExecutionKey> {
        let state = self.state.borrow();
        state.client.execution_of(&state.conv_open.as_ref()?.task)
    }

    fn read_plan(&self, older: bool) -> bool {
        let Some(key) = self.current_execution() else {
            return false;
        };
        let mut state = self.state.borrow_mut();
        let Some(conversation) = state.client.conversation(&key) else {
            return false;
        };
        let cursor = if older {
            let Some(cursor) = conversation
                .plan_detail
                .as_ref()
                .and_then(|p| p.history_cursor)
            else {
                return false;
            };
            Some(cursor)
        } else {
            None
        };
        if let Some((_, pending_cursor)) = conversation.plan_request {
            return pending_cursor == cursor;
        }
        let Some(read) = state.on_plan.clone() else {
            return false;
        };
        state.next_reader_request += 1;
        let request = state.next_reader_request;
        if !read(request, &key, cursor) {
            return false;
        }
        if let Some(conversation) = state.client.conversation_mut(&key) {
            conversation.plan_request = Some((request, cursor));
        }
        true
    }

    fn read_plan_report(&self, id: &str, cursor: Option<&str>) -> bool {
        let Some(key) = self.current_execution() else {
            return false;
        };
        if id.is_empty()
            || !self
                .window
                .get_conversation()
                .plan
                .steps
                .iter()
                .any(|step| step.report == id)
        {
            return false;
        }
        let mut state = self.state.borrow_mut();
        let Some(conversation) = state.client.conversation(&key) else {
            return false;
        };
        let plan_epoch = conversation.plan_epoch;
        let Some(read) = state.on_report.clone() else {
            return false;
        };
        state.next_reader_request += 1;
        let request = state.next_reader_request;
        if !read(request, &key, id, cursor) {
            return false;
        }
        state.pending_plan_report = Some(PendingPlanReport {
            request,
            execution: key,
            open_serial: state.open_serial,
            plan_epoch,
        });
        true
    }

    /// How the app pulls the next frame of the followed history (`next_history_frame`).
    /// Returns false when the request could not be queued.
    pub fn on_history_frame(&self, pull: impl Fn(SubscriptionId) -> bool + 'static) {
        self.state.borrow_mut().on_frame = Some(Rc::new(pull));
        self.request_follow();
    }

    /// How the app reads the machine's settings (`read_settings`), asked when a Settings
    /// page is on view and they were not read on this connection. Returns false when the
    /// request could not be queued; the shell asks again with a later event.
    pub fn on_settings_wanted(&self, read: impl Fn() -> bool + 'static) {
        self.state.borrow_mut().on_settings = Some(Rc::new(read));
        self.request_settings();
    }

    /// Try again on the Settings page after a failed read.
    pub fn retry_settings(&self) {
        if self.state.borrow_mut().client.retry_settings() {
            self.refresh();
        }
    }

    /// Reads the settings when the page on view needs them.
    fn request_settings(&self) {
        let read = {
            let mut state = self.state.borrow_mut();
            let on_view =
                view::page(&state.nav.route(), state.nav.machine()).kind == PageKind::Settings;
            match state.on_settings.clone() {
                Some(read) if on_view && state.client.want_settings() => read,
                _ => return,
            }
        };
        if !read() {
            self.state.borrow_mut().client.settings_not_requested();
        }
    }

    /// Opens a Board card's task where it is decided (`taskRoute`).
    pub fn open_board_card(&self, key: &str) {
        let route = self
            .state
            .borrow()
            .client
            .task(key)
            .map(|view| task_route(view));
        if let Some(route) = route {
            self.open(&route);
        }
    }

    /// Opens a Home line (`t:<task>`, `s:<project>/<sprint>` or `p:<project>`) where it
    /// is decided or shown.
    pub fn open_home_line(&self, key: &str) {
        let route = {
            let state = self.state.borrow();
            state
                .home_open
                .as_ref()
                .and_then(|model| model.route(key).cloned())
        };
        if let Some(route) = route {
            self.open(&route);
        }
    }

    /// A Board card's title takes `lines` lines at its width: the cards are placed again
    /// from the new count on the next turn of the event loop (the report comes from the
    /// card's own layout, which must not change its model while it is laid out).
    pub fn board_card_measured(&self, key: &str, lines: i32) {
        let schedule = self.state.borrow_mut().board_motion.measured(key, lines);
        if !schedule {
            return;
        }
        let state = Rc::downgrade(&self.state);
        let window = self.window.as_weak();
        Timer::single_shot(Duration::ZERO, move || {
            if let (Some(state), Some(window)) = (state.upgrade(), window.upgrade()) {
                let shell = Shell { window, state };
                shell.state.borrow_mut().board_motion.placed();
                shell.draw();
            }
        });
    }

    /// Moves keyboard focus from a Board card by `dx` columns or `dy` rows.
    pub fn move_board_focus(&self, key: &str, dx: i32, dy: i32) {
        let target = {
            let mut state = self.state.borrow_mut();
            let target = board::neighbour(&state.board_places, key, dx, dy);
            if target.is_some() {
                state.board_focus_serial += 1;
            }
            target.map(|target| (target, state.board_focus_serial))
        };
        if let Some((target, serial)) = target {
            self.window.set_board_focus_key(target.into());
            self.window.set_board_focus_serial(serial);
        }
    }

    /// The Conversation page's row identities on view, leaving rows included.
    pub fn conversation_keys(&self) -> Vec<String> {
        let items = self.state.borrow().conv_items.clone();
        items
            .keys()
            .into_iter()
            .map(|key| key.to_string())
            .collect()
    }

    /// Follows the execution of the task on view and pulls its next history frame.
    fn request_follow(&self) {
        let (follow, frame, want, pull) = {
            let mut state = self.state.borrow_mut();
            let key = match state.nav.route() {
                Route::Task {
                    task, tab: None, ..
                } => state.client.execution_of(&task),
                _ => None,
            };
            let want = key.filter(|key| state.client.want_follow(key));
            let pull = state.client.take_frame_pull();
            (state.on_follow.clone(), state.on_frame.clone(), want, pull)
        };
        if let (Some(follow), Some(key)) = (follow, want) {
            if !follow(&key) {
                self.state.borrow_mut().client.follow_not_requested();
            }
        }
        if let (Some(frame), Some(subscription)) = (frame, pull) {
            if !frame(subscription) {
                self.state.borrow_mut().client.frame_not_requested();
            }
        }
    }

    /// Applies one bootstrap event (UI thread only).
    pub fn accept(&self, event: &Event) {
        if let Event::ReportPage {
            reader_request,
            execution,
            report_id,
            cursor,
            result,
        } = event
        {
            let current = self.current_execution();
            let matches_reader = {
                let mut state = self.state.borrow_mut();
                let pending = state.pending_plan_report.take_if(|pending| {
                    pending.request == *reader_request && &pending.execution == execution
                });
                pending.is_some_and(|pending| {
                    current.as_ref() == Some(execution)
                        && state.open_serial == pending.open_serial
                        && state
                            .client
                            .conversation(execution)
                            .is_some_and(|read| read.plan_epoch == pending.plan_epoch)
                })
            };
            if matches_reader {
                let page = result.as_ref().ok();
                self.window.invoke_plan_report_page(
                    report_id.as_str().into(),
                    cursor.as_deref().unwrap_or_default().into(),
                    page.map(|p| p.title.as_str()).unwrap_or_default().into(),
                    page.map(|p| p.content.as_str()).unwrap_or_default().into(),
                    page.and_then(|p| p.next_cursor.as_deref())
                        .unwrap_or_default()
                        .into(),
                    page.is_some(),
                );
            }
            return;
        }
        let changed = {
            let mut state = self.state.borrow_mut();
            let changed = state.client.accept(event);
            if changed {
                state.machine = Self::machine_of(&state.client);
                if !state.framed && startup::frame_ready(&state.client) {
                    state.framed = true;
                    state.timers.clear();
                }
            }
            changed
        };
        if changed {
            self.request_boards();
            self.refresh();
        } else {
            // A history stream became ready or ended: nothing shown changed.
            self.request_follow();
        }
    }

    /// Forgets the client state (a new client starts: its rows start afresh). The frame
    /// stays built.
    pub fn reset_client(&self) {
        {
            let mut state = self.state.borrow_mut();
            let machine = state.nav.machine().to_owned();
            let marks = state.client.legacy_marks().or(state.saved_marks.clone());
            state.client = ClientIndex::new(&machine, marks.as_deref());
        }
        self.refresh();
    }

    fn machine_of(client: &ClientIndex) -> MachineView {
        let mut view = MachineView {
            state: client.state().cloned(),
            projects: client.project_count(),
            ..MachineView::default()
        };
        if let Some(machine) = client.machine() {
            view.name = machine.name.clone();
            view.kind = machine.kind;
        }
        if client.loaded() {
            let home = client.home();
            view.working = Some(home.working.len());
            view.needs_you = Some(home.attention.len());
        }
        view
    }

    fn request_boards(&self) {
        let (read, wanted) = {
            let mut state = self.state.borrow_mut();
            let Some(read) = state.on_board.clone() else {
                return;
            };
            (read, state.client.take_wanted_boards())
        };
        let refused: Vec<_> = wanted.into_iter().filter(|key| !read(key)).collect();
        let mut state = self.state.borrow_mut();
        for key in refused {
            state.client.board_not_requested(key);
        }
    }

    /// The client state changed (UI thread only), for a frame without a client index.
    pub fn set_machine(&self, machine: MachineView) {
        self.state.borrow_mut().machine = machine;
        self.refresh();
    }

    pub fn machine(&self) -> MachineView {
        self.state.borrow().machine.clone()
    }

    pub fn href(&self) -> String {
        self.state.borrow().nav.href().to_owned()
    }

    /// The sidebar rows on view (for tests and the screen-check harness).
    pub fn side_items(&self) -> Vec<SideItem> {
        self.state.borrow().side_items.clone()
    }

    /// The startup screen's wait (normally set by its own timers at 2 s and 15 s).
    pub fn set_waited(&self, waited: Waited) {
        self.state.borrow_mut().waited = waited;
        self.refresh();
    }

    fn start_startup_timers(&self) {
        let mut timers = Vec::new();
        for (ms, waited) in [
            (startup::SLOW_MS, Waited::Slow),
            (startup::LONG_MS, Waited::Long),
        ] {
            let timer = Timer::default();
            let state = Rc::downgrade(&self.state);
            let window = self.window.as_weak();
            timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(ms),
                move || {
                    if let (Some(state), Some(window)) = (state.upgrade(), window.upgrade()) {
                        let shell = Shell { window, state };
                        if !shell.state.borrow().framed {
                            shell.set_waited(waited);
                        }
                    }
                },
            );
            timers.push(timer);
        }
        self.state.borrow_mut().timers = timers;
    }

    /// The address changed in the tab on view: its page starts at the top.
    fn moved(&self, changed: bool) {
        if changed {
            self.refresh();
            self.window.invoke_restore_page_offset(0.);
        }
    }

    /// Opens an address as a new history entry, as a link does.
    pub fn open_href(&self, href: &str) {
        let changed = self.state.borrow_mut().nav.visit_href(href);
        self.moved(changed);
    }

    pub fn open(&self, route: &Route) {
        let changed = self.state.borrow_mut().nav.visit(route);
        self.moved(changed);
    }

    pub fn back(&self) {
        let changed = self.state.borrow_mut().nav.back();
        self.moved(changed);
    }

    pub fn forward(&self) {
        let changed = self.state.borrow_mut().nav.forward();
        self.moved(changed);
    }

    pub fn home(&self) {
        let changed = self.state.borrow_mut().nav.home();
        self.moved(changed);
    }

    /// The tab on view and every tab in strip order.
    pub fn tabs(&self) -> (u64, Vec<u64>) {
        let state = self.state.borrow();
        (
            state.nav.active(),
            state.nav.tabs().into_iter().map(|(id, _)| id).collect(),
        )
    }

    fn keep_layout(&self) {
        let offset = self.window.get_page_offset();
        let mut state = self.state.borrow_mut();
        let active = state.nav.active();
        state.nav.keep_layout(
            active,
            TabLayout {
                page_offset: offset,
            },
        );
    }

    fn show_layout(&self) {
        let layout = {
            let state = self.state.borrow();
            state.nav.layout(state.nav.active())
        };
        self.window.invoke_restore_page_offset(layout.page_offset);
    }

    /// Opens a new tab on Home and shows it.
    pub fn add_tab(&self) -> u64 {
        self.keep_layout();
        let id = self.state.borrow_mut().nav.add_tab();
        self.refresh();
        self.show_layout();
        id
    }

    /// Shows tab `id`; the tab it replaces keeps its layout in the background.
    pub fn select_tab(&self, id: u64) {
        self.keep_layout();
        let changed = self.state.borrow_mut().nav.select_tab(id);
        if changed {
            self.refresh();
            self.show_layout();
        }
    }

    pub fn close_tab(&self, id: u64) {
        let active = self.state.borrow().nav.active();
        if id != active {
            self.keep_layout();
        }
        let changed = self.state.borrow_mut().nav.close_tab(id);
        if changed {
            self.refresh();
            self.show_layout();
        }
    }

    /// The remembered sidebar width, as stored.
    pub fn stored_sidebar_width(&self) -> f64 {
        self.state
            .borrow()
            .prefs
            .get(SIDEBAR_WIDTH_KEY)
            .as_f64()
            .unwrap_or(SIDEBAR_DEFAULT as f64)
    }

    /// Opens sidebar row `index` (a project, task, sprint, pinned task or "All N").
    pub fn activate_side_row(&self, index: usize) {
        let (route, expand) = {
            let state = self.state.borrow();
            let Some(item) = state.side_items.get(index) else {
                return;
            };
            let machine = state.nav.machine().to_owned();
            // Opening a folded project that has rows also shows them (ProjectRow).
            let expand = (item.kind == SideKind::Project && item.expandable && !item.expanded)
                .then(|| item.project.clone());
            (sidebar::item_route(item, &machine, &state.client), expand)
        };
        if let Some(project) = expand {
            self.set_expanded(&project, true);
        }
        if let Some(route) = route {
            self.open(&route);
        }
    }

    /// Shows or hides the tasks of the project row `index`.
    pub fn toggle_side_row(&self, index: usize) {
        let target = {
            let state = self.state.borrow();
            state
                .side_items
                .get(index)
                .filter(|item| item.kind == SideKind::Project && item.expandable)
                .map(|item| (item.project.clone(), !item.expanded))
        };
        if let Some((project, open)) = target {
            self.set_expanded(&project, open);
            self.refresh();
        }
    }

    fn set_expanded(&self, project: &str, open: bool) {
        let mut state = self.state.borrow_mut();
        state.sidebar.expanded.insert(project.to_owned(), open);
        let value = state.sidebar.expanded_value();
        let _ = state.prefs.set(sidebar::EXPANDED_KEY, &value);
    }

    /// Shows Projects or Active work.
    pub fn select_sidebar_view(&self, view: SidebarView) {
        {
            let mut state = self.state.borrow_mut();
            if state.sidebar.view == view {
                return;
            }
            state.sidebar.view = view;
            let _ = state.prefs.set(sidebar::VIEW_KEY, &json!(view.id()));
        }
        self.refresh();
    }

    fn retry(&self) {
        let retry = self.state.borrow().on_retry.clone();
        if let Some(retry) = retry {
            retry();
        }
    }

    fn wire(&self) {
        let w = &self.window;
        let shell = Rc::downgrade(&self.state);
        let window = w.as_weak();
        let with = move |act: &dyn Fn(&Shell)| {
            if let (Some(state), Some(window)) = (shell.upgrade(), window.upgrade()) {
                act(&Shell { window, state });
            }
        };
        let with = Rc::new(with);

        let on = with.clone();
        w.on_minimize_requested(move || {
            on(&|shell| {
                let ops = shell.state.borrow().ops.clone();
                ops.minimize(&shell.window);
            })
        });
        let on = with.clone();
        w.on_maximize_requested(move || {
            on(&|shell| {
                let ops = shell.state.borrow().ops.clone();
                let maximized = ops.toggle_maximize(&shell.window);
                shell.window.set_window_maximized(maximized);
            })
        });
        let on = with.clone();
        w.on_close_requested(move || {
            on(&|shell| {
                let ops = shell.state.borrow().ops.clone();
                ops.close(&shell.window);
            })
        });
        let on = with.clone();
        w.on_drag_requested(move || {
            on(&|shell| {
                let ops = shell.state.borrow().ops.clone();
                ops.drag(&shell.window);
            })
        });
        let on = with.clone();
        w.on_back_requested(move || on(&|shell| shell.back()));
        let on = with.clone();
        w.on_forward_requested(move || on(&|shell| shell.forward()));
        let on = with.clone();
        w.on_home_requested(move || on(&|shell| shell.home()));
        let on = with.clone();
        w.on_settings_retry_requested(move || on(&|shell| shell.retry_settings()));
        let on = with.clone();
        w.on_nav_requested(move |id| {
            on(&|shell| {
                let machine = shell.state.borrow().nav.machine().to_owned();
                if let Some(route) = view::destination_route(id.as_str(), &machine) {
                    shell.open(&route);
                }
            })
        });
        let on = with.clone();
        w.on_settings_requested(move || on(&|shell| shell.open(&view::settings_route())));
        let on = with.clone();
        w.on_next_action_requested(move || {
            on(&|shell| {
                // A task's Answer reveals its question (`reveal(".dc:not(.dc-done)")`).
                if shell.window.get_next_action_label() == view::ANSWER {
                    shell.window.invoke_focus_question();
                    return;
                }
                let machine = shell.state.borrow().nav.machine().to_owned();
                shell.open(&view::next_action_route(&machine));
            })
        });
        let on = with.clone();
        w.on_band_action_requested(move || on(&|shell| shell.retry()));
        let on = with.clone();
        w.on_startup_retry_requested(move || on(&|shell| shell.retry()));
        let on = with.clone();
        w.on_side_row_activated(move |index| {
            on(&|shell| shell.activate_side_row(index.max(0) as usize))
        });
        let on = with.clone();
        w.on_side_row_toggled(move |index| {
            on(&|shell| shell.toggle_side_row(index.max(0) as usize))
        });
        let on = with.clone();
        w.on_sidebar_view_selected(move |id| {
            on(&|shell| {
                if let Some(view) = SidebarView::from_id(id.as_str()) {
                    shell.select_sidebar_view(view);
                }
            })
        });
        let on = with.clone();
        w.on_tab_selected(move |id| {
            on(&|shell| {
                if let Some(id) = tab_id(id.as_str()) {
                    shell.select_tab(id);
                }
            })
        });
        let on = with.clone();
        w.on_tab_close_requested(move |id| {
            on(&|shell| {
                if let Some(id) = tab_id(id.as_str()) {
                    shell.close_tab(id);
                }
            })
        });
        let on = with.clone();
        w.on_tab_move_requested(move |id, to| {
            on(&|shell| {
                let moved = tab_id(id.as_str()).is_some_and(|id| {
                    shell
                        .state
                        .borrow_mut()
                        .nav
                        .move_tab(id, to.max(0) as usize)
                });
                if moved {
                    shell.refresh();
                }
            })
        });
        let on = with.clone();
        w.on_tab_new_requested(move || {
            on(&|shell| {
                shell.add_tab();
            })
        });
        let on = with.clone();
        w.on_board_card_opened(move |key| on(&|shell| shell.open_board_card(key.as_str())));
        let on = with.clone();
        w.on_board_card_moved(move |key, dx, dy| {
            on(&|shell| shell.move_board_focus(key.as_str(), dx, dy))
        });
        let on = with.clone();
        w.on_board_card_measured(move |key, lines| {
            on(&|shell| shell.board_card_measured(key.as_str(), lines))
        });
        let on = with.clone();
        w.on_board_archive_requested(move || {
            on(&|shell| {
                let machine = shell.state.borrow().nav.machine().to_owned();
                shell.open(&Route::Archive { machine });
            })
        });
        let on = with.clone();
        w.on_home_need_opened(move |key| on(&|shell| shell.open_home_line(key.as_str())));
        let on = with.clone();
        w.on_home_project_opened(move |key| on(&|shell| shell.open_home_line(key.as_str())));
        let on = with.clone();
        w.on_home_inbox_requested(move || {
            on(&|shell| {
                let machine = shell.state.borrow().nav.machine().to_owned();
                shell.open(&Route::Inbox { machine });
            })
        });
        let on = with.clone();
        w.on_plan_read(move |older| {
            let accepted = std::cell::Cell::new(false);
            on(&|shell| accepted.set(shell.read_plan(older)));
            accepted.get()
        });
        let on = with.clone();
        w.on_plan_report_read(move |id, cursor| {
            let accepted = std::cell::Cell::new(false);
            on(&|shell| {
                accepted.set(shell.read_plan_report(
                    id.as_str(),
                    (!cursor.is_empty()).then_some(cursor.as_str()),
                ));
            });
            accepted.get()
        });
        let on = with.clone();
        w.on_conversation_item_exited(move |key| {
            on(&|shell| {
                let items = shell.state.borrow().conv_items.clone();
                items.finish_exit(key.as_str());
            })
        });
        let on = with.clone();
        w.on_inspector_chosen_changed(move |open| {
            on(&|shell| {
                // A failed write keeps the choice for this session.
                let _ = shell
                    .state
                    .borrow_mut()
                    .prefs
                    .set(INSPECTOR_HIDDEN_KEY, &json!(!open));
            })
        });
        let on = with;
        w.on_sidebar_width_committed(move |width| {
            on(&|shell| {
                let width = width.round().clamp(SIDEBAR_MIN as f32, SIDEBAR_MAX as f32);
                // A failed write keeps the width for this session; the next resize tries again.
                let _ = shell
                    .state
                    .borrow_mut()
                    .prefs
                    .set(SIDEBAR_WIDTH_KEY, &json!(width as u64));
            })
        });
    }

    /// The row on view for the seen marks: the open task, sprint or sprint board.
    fn open_row(route: &Route, client: &ClientIndex) -> Option<VisibleRow> {
        let project = |id: &str| ProjectKey {
            machine_id: client.machine_id().clone(),
            project_id: id.into(),
        };
        match route {
            Route::Task { task, .. } => client
                .task(task)
                .map(|view| VisibleRow::Task(view.key.clone())),
            Route::Sprint {
                project: p, sprint, ..
            } => Some(VisibleRow::Sprint(SprintKey {
                project: project(p),
                sprint_id: sprint.as_str().into(),
            })),
            Route::Project {
                project: p,
                scope: Scope::Sprint(sprint),
                ..
            } => Some(VisibleRow::SprintBoard(SprintKey {
                project: project(p),
                sprint_id: sprint.as_str().into(),
            })),
            _ => None,
        }
    }

    /// Keeps the seen marks and the live tab work in step with the address on view.
    fn sync(&self) {
        let (work, pause, resume) = {
            let mut state = self.state.borrow_mut();
            let state = &mut *state;
            let route = state.nav.route();
            let open = Self::open_row(&route, &state.client);
            state.client.set_open(open);
            if let Some(marks) = state.client.legacy_marks() {
                if state.saved_marks.as_ref() != Some(&marks) {
                    let key = unseen_key(state.nav.machine());
                    // A failed write keeps the marks for this session; the next change tries again.
                    if state.store.set(&key, &marks).is_ok() {
                        state.saved_marks = Some(marks);
                    }
                }
            }
            let on_view = (state.nav.active(), state.nav.href().to_owned());
            if !state.framed || state.live.as_ref() == Some(&on_view) {
                (state.work.clone(), None, None)
            } else {
                let pause = state.live.take().map(|(tab, _)| tab);
                state.live = Some(on_view.clone());
                (state.work.clone(), pause, Some((on_view.0, route)))
            }
        };
        if let Some(tab) = pause {
            work.pause(tab);
        }
        if let Some((tab, route)) = resume {
            work.resume(tab, &route);
        }
    }

    /// The name of the place `route` shows: the tab title, with the project, task and
    /// sprint names the client has read (tabs.ts `tabTitle`).
    fn named(route: &Route, client: &ClientIndex) -> String {
        tab_title(
            route,
            |project| {
                client
                    .projects()
                    .iter()
                    .find(|summary| summary.project.id.as_str() == project)
                    .map(|summary| summary.project.name.clone())
            },
            |task| client.task(task).map(|view| view.title().to_owned()),
            |sprint| {
                client.projects().iter().find_map(|summary| {
                    summary
                        .sprints
                        .iter()
                        .find(|s| s.id.as_str() == sprint)
                        .map(|s| sprint_title(s).to_owned())
                })
            },
        )
    }

    /// The title band's place (`crumb` in frame.tsx), naming its object once read.
    fn crumb(route: &Route, client: &ClientIndex) -> String {
        match route {
            Route::Root | Route::Home { .. } | Route::Settings { .. } | Route::NotFound { .. } => {
                view::crumb(route)
            }
            other => Self::named(other, client),
        }
    }

    /// The project a task's or sprint's place starts with (`.crumbs > a` in frame.tsx),
    /// once its name is read; empty for every other place.
    fn crumb_project(route: &Route, client: &ClientIndex) -> String {
        let named = |project: &str| {
            client
                .projects()
                .iter()
                .find(|summary| summary.project.id.as_str() == project)
                .map(|summary| summary.project.name.clone())
        };
        match route {
            Route::Task { task, .. } => client.task(task).map(|view| view.project.name.clone()),
            Route::Sprint { project, .. } => named(project),
            _ => None,
        }
        .unwrap_or_default()
    }

    /// A task's checkout chip (BranchChip in task-chrome.tsx): its branch in the mono
    /// face, else Worktree or Project folder; nothing for a project without Git.
    fn chip(route: &Route, client: &ClientIndex) -> (String, bool) {
        let Route::Task { task, .. } = route else {
            return (String::new(), false);
        };
        let Some(view) = client.task(task) else {
            return (String::new(), false);
        };
        if view.has_git == Some(false) {
            return (String::new(), false);
        }
        if let Some(branch) = view
            .presentation()
            .checkout_branch
            .as_ref()
            .filter(|b| !b.is_empty())
        {
            return (branch.clone(), true);
        }
        let worktree = matches!(
            view.checkout(),
            Some(workspace_client_core::model::Checkout::Worktree { .. })
        );
        (
            if worktree {
                "Worktree"
            } else {
                "Project folder"
            }
            .into(),
            false,
        )
    }

    fn tab_titles(state: &State) -> Vec<KitTab> {
        state
            .nav
            .tabs()
            .into_iter()
            .map(|(id, route)| KitTab {
                id: id.to_string().into(),
                title: Self::named(&route, &state.client).into(),
            })
            .collect()
    }

    fn side_rows(items: &[SideItem]) -> Vec<ShellSideRow> {
        items
            .iter()
            .map(|item| ShellSideRow {
                kind: match item.kind {
                    SideKind::Loading => ShellSideKind::Loading,
                    SideKind::Heading => ShellSideKind::Heading,
                    SideKind::Pinned => ShellSideKind::Pinned,
                    SideKind::ViewHead => ShellSideKind::ViewHead,
                    SideKind::Empty => ShellSideKind::Empty,
                    SideKind::Project => ShellSideKind::Project,
                    SideKind::Sprint => ShellSideKind::Sprint,
                    SideKind::Task => ShellSideKind::Task,
                    SideKind::All => ShellSideKind::All,
                    SideKind::Setting => ShellSideKind::Setting,
                    SideKind::Machine => ShellSideKind::Machine,
                },
                title: item.title.as_str().into(),
                spoken: item.spoken.as_str().into(),
                word: item.word.as_str().into(),
                warn: item.warn,
                working: item.working,
                current: item.current,
                unseen: item.unseen,
                nested: item.nested,
                expanded: item.expanded,
                expandable: item.expandable,
                tile: item.tile.as_str().into(),
                tile_index: item.tile_index as i32,
                icon: item.icon.into(),
                tone: item.tone.into(),
                caption: item.caption.as_str().into(),
                badge: item.badge.as_str().into(),
                badge_icon: item.badge_icon.into(),
                badge_tone: item.badge_tone.into(),
            })
            .collect()
    }

    /// Pushes the address, page, tabs, title band, sidebar, band and Inspector to the
    /// window, keeps seen marks and tab work in step, and follows the conversation on
    /// view.
    pub fn refresh(&self) {
        self.draw();
        self.request_follow();
        self.request_settings();
    }

    /// The Conversation page of the task on view: the first read and a newly opened
    /// conversation show their rows at once; later pages animate what they change.
    fn draw_conversation(&self, state: &mut State, kind: &PageKind) {
        let PageKind::Conversation { task } = kind else {
            state.conv_open = None;
            return;
        };
        let opened = state
            .conv_open
            .as_ref()
            .is_none_or(|open| &open.task != task);
        if opened {
            state.open_serial += 1;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64);
        let mut model = conversation::conversation(&state.client, task, state.open_serial, now);
        let read = model.view.state != ConvState::Loading;
        let was_read = !opened && state.conv_open.as_ref().is_some_and(|open| open.read);
        let settled = read && model.facts_ready;
        let was_settled = !opened && state.conv_open.as_ref().is_some_and(|open| open.settled);
        // A conversation whose history and facts are first both read after it opened is
        // shown as a fresh opening: the page goes to its current result, or else to its
        // latest entry (session.tsx reveals once the facts are read).
        if settled && !was_settled && !opened {
            state.open_serial += 1;
            model.view.open_serial = state.open_serial;
        }
        if opened || !was_read {
            state.conv_items.reset_items(model.items);
        } else {
            state.conv_items.set_items(model.items);
        }
        self.window.set_conversation(model.view);
        state.conv_open = Some(OpenConversation {
            task: task.clone(),
            read,
            settled: settled || was_settled,
        });
    }

    /// The Board page on view: a newly opened board (or another scope) places its cards
    /// at once; later draws update the cards in place, so a card whose column changed
    /// crosses to its new place (see [`board::BoardMotion`]).
    fn draw_board(&self, state: &mut State, kind: &PageKind) {
        let PageKind::Board { project } = kind else {
            // Leaving the Board drops its cards; it places them afresh when shown again.
            if state.board_open.take().is_some() {
                state.board_cards.set_vec(Vec::new());
                state.board_places.clear();
            }
            return;
        };
        let opened = state.board_open.as_ref() != Some(project);
        if opened {
            state.board_motion.restart();
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64);
        let model = board::board(
            &state.client,
            project.as_deref(),
            now,
            &mut state.board_motion,
        );
        // Cards are reconciled by task, so a card that changes column keeps its element
        // (and crosses) even when the same read adds or removes other cards.
        if opened {
            state.board_cards.set_vec(model.cards);
        } else {
            sync_keyed_rows(&state.board_cards, model.cards, |card| card.key.clone());
        }
        self.window.set_board(model.view);
        self.window
            .set_board_columns(ModelRc::new(VecModel::from(model.columns)));
        state.board_places = model.places;
        state.board_open = Some(project.clone());
    }

    /// Home on view: what needs the owner and the machine's projects, with their ages.
    fn draw_home(&self, state: &mut State, kind: &PageKind) {
        if *kind != PageKind::Home {
            if state.home_open.take().is_some() {
                state.home_needs.set_vec(Vec::new());
                state.home_projects.set_vec(Vec::new());
            }
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64);
        let model = home::home(&state.client, now);
        sync_rows(&state.home_needs, model.needs.clone());
        sync_rows(&state.home_projects, model.projects.clone());
        self.window.set_home(model.view.clone());
        state.home_open = Some(model);
    }

    fn draw(&self) {
        self.sync();
        let mut state = self.state.borrow_mut();
        let route = state.nav.route();
        // The Settings pages have their own sidebar (`Nav` in frame.tsx).
        let items = if matches!(route, Route::Settings { .. }) {
            sidebar::settings_nav(
                &route,
                state.nav.machine(),
                &state.machine.name,
                state.machine.connected(),
                1,
            )
        } else {
            sidebar::sidebar(&state.client, &route, &state.sidebar)
        };
        state.side_items = items;
        let kind = view::page(&route, state.nav.machine()).kind;
        self.draw_conversation(&mut state, &kind);
        self.draw_board(&mut state, &kind);
        self.draw_home(&mut state, &kind);
        if kind == PageKind::Settings {
            let shown = (state.client.settings().clone(), state.client.unreachable());
            if state.settings_shown.as_ref() != Some(&shown) {
                self.window.set_settings(settings::settings(&state.client));
                state.settings_shown = Some(shown);
            }
        }
        let state = &*state;
        let machine = &state.machine;
        let client = &state.client;
        let w = &self.window;

        // Startup.
        w.set_framed(state.framed);
        match startup::startup_view(client, state.framed, state.waited) {
            StartupView::Framed => {}
            StartupView::Starting { line } => {
                w.set_startup_state(ShellStartupState::Starting);
                w.set_startup_line(line.unwrap_or_default().into());
                w.set_startup_reason(SharedString::new());
            }
            StartupView::Failed { reason } => {
                w.set_startup_state(ShellStartupState::Failed);
                w.set_startup_line(SharedString::new());
                w.set_startup_reason(reason.unwrap_or_default().into());
            }
        }

        // Page.
        let mut page = view::page(&route, state.nav.machine());
        let first_run =
            page.kind == PageKind::Home && client.loaded() && client.project_count() == 0;
        if first_run {
            page.title = startup::NO_PROJECTS.into();
            page.message = startup::NO_PROJECTS_NOTE.into();
        }
        if matches!(
            page.kind,
            PageKind::Placeholder | PageKind::Conversation { .. } | PageKind::Board { .. }
        ) {
            page.title = Self::named(&route, client);
        }
        w.set_address(state.nav.href().into());
        w.set_page(match page.kind {
            PageKind::Home if first_run => ShellPage::NoProjects,
            PageKind::Home => ShellPage::Home,
            PageKind::NotFound => ShellPage::NotFound,
            PageKind::Conversation { .. } => ShellPage::Conversation,
            PageKind::Board { .. } => ShellPage::Board,
            PageKind::Settings => ShellPage::Settings,
            PageKind::Placeholder => ShellPage::Placeholder,
        });
        w.set_page_title(page.title.into());
        w.set_page_message(page.message.into());
        w.set_crumb(Self::crumb(&route, client).into());
        w.set_crumb_project(Self::crumb_project(&route, client).into());
        let (chip, chip_mono) = Self::chip(&route, client);
        w.set_chip(chip.into());
        w.set_chip_mono(chip_mono);
        w.set_task_menu(matches!(&route, Route::Task { task, .. } if client.task(task).is_some()));
        w.set_settings_current(matches!(route, Route::Settings { .. }));
        w.set_phone_back(view::phone_back(&route, state.nav.can_back()));
        w.set_can_go_back(state.nav.can_back());
        w.set_can_go_forward(state.nav.can_forward());
        let answering = matches!(&route, Route::Task { task, .. } if client.task(task).is_some_and(|view| view::answering(view)));
        w.set_next_action_label(
            if answering {
                Some(view::ANSWER)
            } else {
                view::next_action(&route)
            }
            .unwrap_or_default()
            .into(),
        );

        // Tabs.
        w.set_tabs(ModelRc::new(VecModel::from(Self::tab_titles(state))));
        w.set_active_tab(state.nav.active().to_string().into());

        // Title band and sidebar.
        let facts: Vec<ShellFact> = view::facts(&route, machine)
            .into_iter()
            .map(|fact| ShellFact {
                text: fact.text.into(),
                warn: fact.warn,
            })
            .collect();
        w.set_facts(ModelRc::new(VecModel::from(facts)));
        let destinations = if matches!(route, Route::Settings { .. }) {
            view::settings_destinations()
        } else {
            view::destinations(&route)
        };
        let items: Vec<ShellNavItem> = destinations
            .into_iter()
            .map(|row| ShellNavItem {
                id: row.id.into(),
                label: row.label.into(),
                current: row.current,
                icon: row.icon.into(),
                strong: row.strong,
                off_reason: row.off_reason.into(),
                count: if client.loaded() && row.label != "Back to workspace" {
                    sidebar::destination_count(row.id, client)
                        .map(|count| SharedString::from(count.to_string()))
                        .unwrap_or_default()
                } else {
                    SharedString::new()
                },
            })
            .collect();
        w.set_nav_items(ModelRc::new(VecModel::from(items)));
        w.set_side_rows(ModelRc::new(VecModel::from(Self::side_rows(
            &state.side_items,
        ))));
        w.set_sidebar_view(state.sidebar.view.id().into());

        // Machine, band and Inspector.
        w.set_machine_name(machine.name.as_str().into());
        w.set_connected(machine.connected());
        match view::band(machine) {
            Some(text) => {
                w.set_band(ShellBand::Lost);
                w.set_band_text(text.into());
            }
            None => {
                w.set_band(ShellBand::None);
                w.set_band_text(SharedString::new());
            }
        }
        let kv: Vec<ShellKv> = view::machine_facts(machine)
            .into_iter()
            .map(|(name, value)| ShellKv {
                name: name.into(),
                value: value.into(),
            })
            .collect();
        w.set_machine_facts(ModelRc::new(VecModel::from(kv)));
    }

    /// Opens a pane: docked when it fits, otherwise as a sheet or, on a phone, a page.
    pub fn open_pane(&self, pane: KitPane) {
        self.window.invoke_open_pane(pane);
    }
}

#[cfg(test)]
mod board_tests;
#[cfg(test)]
mod conversation_tests;
#[cfg(test)]
mod phone_tests;
#[cfg(test)]
mod settings_tests;
#[cfg(test)]
mod tests;
