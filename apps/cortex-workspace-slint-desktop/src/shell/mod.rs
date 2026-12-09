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

pub mod client;
pub mod nav;
pub mod seed;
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
use slint::{ComponentHandle, LogicalSize, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::{cell::RefCell, io, path::Path, rc::Rc, time::Duration};
use workspace_client_core::{
    bootstrap::Event,
    model::{ProjectKey, SprintKey},
    nav::{
        router::{Route, Scope},
        tabs::tab_title,
    },
    persist::{
        prefs::{Preferences, SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN},
        storage::{FileStorage, MemoryStorage, Storage},
    },
    store::{selectors::sprint_title, unseen::VisibleRow},
};
use workspace_slint_ui::{
    KitHost, KitPane, KitTab, ShellBand, ShellFact, ShellKv, ShellNavItem, ShellPage, ShellSideKind,
    ShellSideRow, ShellStartupState, ShellWindow,
};

/// The preference that remembers the sidebar width (prefs.ts, 220 to 360 px, 272 default).
pub const SIDEBAR_WIDTH_KEY: &str = "cw.ws.sidebarWidth";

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
        let store = SharedStorage(Rc::new(RefCell::new(storage.state)));
        let marks = store.get(&unseen_key(&options.machine)).ok().flatten();
        let client = ClientIndex::new(&options.machine, marks.as_deref());
        let sidebar = SidebarPrefs::read(&prefs);
        let framed = !options.startup;
        window.set_framed(framed);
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

    /// Applies one bootstrap event (UI thread only).
    pub fn accept(&self, event: &Event) {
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
        for (ms, waited) in [(startup::SLOW_MS, Waited::Slow), (startup::LONG_MS, Waited::Long)] {
            let timer = Timer::default();
            let state = Rc::downgrade(&self.state);
            let window = self.window.as_weak();
            timer.start(TimerMode::SingleShot, Duration::from_millis(ms), move || {
                if let (Some(state), Some(window)) = (state.upgrade(), window.upgrade()) {
                    let shell = Shell { window, state };
                    if !shell.state.borrow().framed {
                        shell.set_waited(waited);
                    }
                }
            });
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
        state.nav.keep_layout(active, TabLayout { page_offset: offset });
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
        w.on_nav_requested(move |id| {
            on(&|shell| {
                let machine = shell.state.borrow().nav.machine().to_owned();
                if let Some(route) = view::destination_route(id.as_str(), &machine) {
                    shell.open(&route);
                }
            })
        });
        let on = with.clone();
        w.on_next_action_requested(move || {
            on(&|shell| {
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
        w.on_side_row_toggled(move |index| on(&|shell| shell.toggle_side_row(index.max(0) as usize)));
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
                let moved = tab_id(id.as_str())
                    .is_some_and(|id| shell.state.borrow_mut().nav.move_tab(id, to.max(0) as usize));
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
            Route::Task { task, .. } => client.task(task).map(|view| VisibleRow::Task(view.key.clone())),
            Route::Sprint { project: p, sprint, .. } => Some(VisibleRow::Sprint(SprintKey {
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
            })
            .collect()
    }

    /// Pushes the address, page, tabs, title band, sidebar, band and Inspector to the
    /// window, and keeps seen marks and tab work in step.
    pub fn refresh(&self) {
        self.sync();
        let mut state = self.state.borrow_mut();
        let route = state.nav.route();
        let items = sidebar::sidebar(&state.client, &route, &state.sidebar);
        state.side_items = items;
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
        let first_run = page.kind == PageKind::Home && client.loaded() && client.project_count() == 0;
        if first_run {
            page.title = startup::NO_PROJECTS.into();
            page.message = startup::NO_PROJECTS_NOTE.into();
        }
        if page.kind == PageKind::Placeholder {
            page.title = Self::named(&route, client);
        }
        w.set_address(state.nav.href().into());
        w.set_page(match page.kind {
            PageKind::Home if first_run => ShellPage::NoProjects,
            PageKind::Home => ShellPage::Home,
            PageKind::NotFound => ShellPage::NotFound,
            PageKind::Placeholder => ShellPage::Placeholder,
        });
        w.set_page_title(page.title.into());
        w.set_page_message(page.message.into());
        w.set_crumb(Self::crumb(&route, client).into());
        w.set_can_go_back(state.nav.can_back());
        w.set_can_go_forward(state.nav.can_forward());
        w.set_next_action_label(view::next_action(&route).unwrap_or_default().into());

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
        let items: Vec<ShellNavItem> = view::destinations(&route)
            .into_iter()
            .map(|row| ShellNavItem {
                id: row.id.into(),
                label: row.label.into(),
                current: row.current,
                count: if client.loaded() {
                    sidebar::destination_count(row.id, client)
                        .map(|count| SharedString::from(count.to_string()))
                        .unwrap_or_default()
                } else {
                    SharedString::new()
                },
            })
            .collect();
        w.set_nav_items(ModelRc::new(VecModel::from(items)));
        w.set_side_rows(ModelRc::new(VecModel::from(Self::side_rows(&state.side_items))));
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
mod tests;
