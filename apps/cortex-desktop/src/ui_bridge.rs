//! Glue between `Backend` + presenter rows and the Slint `MainWindow`.
//! Holds only UI navigation state; every decision about what to show comes from `presenter`.

use crate::dispatch::{reply_channel, Action, Coalescer, Command, RefreshReq, Reply, Snapshot, Worker};
use crate::fake_backend::now_secs;
use crate::error_text::humanize_error;
use crate::presenter::*;
use crate::view_model::Backend;
use crate::{
    CheckRow, FeedKind, FeedRow, MainWindow, Page, ProjectRow, StatusKind, TaskRow,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;

pub fn status_kind(s: UiStatus) -> StatusKind {
    match s {
        UiStatus::Idle => StatusKind::Idle,
        UiStatus::Running => StatusKind::Running,
        UiStatus::Warning => StatusKind::Warning,
        UiStatus::Danger => StatusKind::Danger,
        UiStatus::Okay => StatusKind::Okay,
    }
}

fn feed_kind(k: FeedKindData) -> FeedKind {
    match k {
        FeedKindData::Owner => FeedKind::Owner,
        FeedKindData::Coordinator => FeedKind::Coordinator,
        FeedKindData::Code => FeedKind::Code,
        FeedKindData::Worker => FeedKind::Worker,
        FeedKindData::PlanHead => FeedKind::PlanHead,
        FeedKindData::PlanNode => FeedKind::PlanNode,
        FeedKindData::Note => FeedKind::Note,
    }
}

fn to_project(r: &ProjectRowData) -> ProjectRow {
    ProjectRow { id: r.id.as_str().into(), name: r.name.as_str().into(), root: r.root.as_str().into(), selected: r.selected }
}

fn to_task(r: &TaskRowData) -> TaskRow {
    TaskRow {
        id: r.id.as_str().into(),
        title: r.title.as_str().into(),
        status: status_kind(r.status),
        status_label: r.status_label.as_str().into(),
        updated: r.updated.as_str().into(),
        selected: r.selected,
    }
}

fn to_feed(r: &FeedRowData) -> FeedRow {
    FeedRow {
        id: r.id.as_str().into(),
        kind: feed_kind(r.kind),
        title: r.title.as_str().into(),
        text: r.text.as_str().into(),
        status: status_kind(r.status),
        status_label: r.status_label.as_str().into(),
        route: r.route.as_str().into(),
        detail: r.detail.as_str().into(),
        first: r.first,
    }
}

fn to_check(r: &CheckRowData) -> CheckRow {
    CheckRow { name: r.name.as_str().into(), status: status_kind(r.status), label: r.label.as_str().into() }
}

/// Updates `model` in place to equal `new`, touching only rows that differ, so that
/// per-row UI state (expanded worker rows) and scroll position survive refreshes.
pub fn sync_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, new: Vec<T>) {
    let old_len = model.row_count();
    for (i, item) in new.iter().enumerate() {
        if i < old_len {
            if model.row_data(i).as_ref() != Some(item) {
                model.set_row_data(i, item.clone());
            }
        } else {
            model.push(item.clone());
        }
    }
    while model.row_count() > new.len() {
        model.remove(model.row_count() - 1);
    }
}

#[derive(Default)]
struct Nav {
    project: Option<String>,
    task: Option<String>,
    page_task: bool,
    page_new_task: bool,
}

pub type FolderPicker = Arc<dyn Fn() -> String + Send + Sync>;

pub struct Controller {
    win: Weak<MainWindow>,
    worker: Worker,
    replies: Receiver<Reply>,
    reply_tx: Sender<Reply>,
    wake: Arc<dyn Fn() + Send + Sync>,
    picker: FolderPicker,
    nav: RefCell<Nav>,
    /// Mutating commands submitted and not yet answered (drives the `busy` property).
    mutations: Cell<usize>,
    refresh_in_flight: Cell<bool>,
    refresh_again: Cell<bool>,
    picking: Cell<bool>,
    /// The banner currently shows a refresh failure (cleared by the next clean refresh).
    refresh_error: Cell<bool>,
    reset_key: Cell<i32>,
    projects: Rc<VecModel<ProjectRow>>,
    tasks: Rc<VecModel<TaskRow>>,
    feed: Rc<VecModel<FeedRow>>,
    options: Rc<VecModel<SharedString>>,
    checks: Rc<VecModel<CheckRow>>,
}

/// Wires models, callbacks and backend notifications to `win`, then starts the first refresh.
/// Every backend call runs on a worker thread; replies are applied on the UI thread.
pub fn attach(win: &MainWindow, backend: Arc<dyn Backend>) -> Rc<Controller> {
    attach_with(win, backend, Arc::new(pick_folder))
}

pub fn attach_with(win: &MainWindow, backend: Arc<dyn Backend>, picker: FolderPicker) -> Rc<Controller> {
    let (reply_tx, replies) = reply_channel();
    let wake_gate = Arc::new(Coalescer::default());
    let wake: Arc<dyn Fn() + Send + Sync> = {
        let weak = win.as_weak();
        let gate = wake_gate.clone();
        Arc::new(move || {
            if gate.try_begin() {
                let weak = weak.clone();
                let gate = gate.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    gate.finish();
                    if let Some(w) = weak.upgrade() {
                        w.invoke_replies_ready();
                    }
                });
            }
        })
    };
    let c = Rc::new(Controller {
        win: win.as_weak(),
        worker: Worker::spawn(backend.clone(), reply_tx.clone(), wake.clone()),
        replies,
        reply_tx,
        wake,
        picker,
        nav: RefCell::new(Nav::default()),
        mutations: Cell::new(0),
        refresh_in_flight: Cell::new(false),
        refresh_again: Cell::new(false),
        picking: Cell::new(false),
        refresh_error: Cell::new(false),
        reset_key: Cell::new(0),
        projects: Rc::new(VecModel::default()),
        tasks: Rc::new(VecModel::default()),
        feed: Rc::new(VecModel::default()),
        options: Rc::new(VecModel::default()),
        checks: Rc::new(VecModel::default()),
    });
    win.set_projects(ModelRc::from(c.projects.clone()));
    win.set_tasks(ModelRc::from(c.tasks.clone()));
    win.set_feed(ModelRc::from(c.feed.clone()));
    win.set_question_options(ModelRc::from(c.options.clone()));
    win.set_result_checks(ModelRc::from(c.checks.clone()));

    let cc = c.clone();
    win.on_select_project(move |id| cc.select_project(&id));
    let cc = c.clone();
    win.on_open_task(move |id| cc.open_task(&id));
    let cc = c.clone();
    win.on_open_new_task(move || cc.open_new_task());
    let cc = c.clone();
    win.on_back_to_project(move || cc.back_to_project());
    let cc = c.clone();
    win.on_create_project(move |n, r| cc.create_project(&n, &r));
    let cc = c.clone();
    win.on_create_task(move |g| cc.create_task(&g));
    let cc = c.clone();
    win.on_send_message(move |t| cc.send_message(&t));
    let cc = c.clone();
    win.on_answer_question(move |q, a| cc.answer(&q, &a));
    let cc = c.clone();
    win.on_stop_task(move || cc.stop());
    let cc = c.clone();
    win.on_refresh_requested(move || cc.request_refresh());
    let cc = c.clone();
    win.on_replies_ready(move || cc.drain());
    let cc = c.clone();
    win.on_browse_folder(move || cc.browse());
    let cc = c.clone();
    win.on_dismiss_error(move || cc.dismiss_error());

    // Backend -> UI thread: a burst of notifications schedules a single refresh request.
    let gate = Arc::new(Coalescer::default());
    let weak = win.as_weak();
    backend.subscribe(Box::new(move || {
        if gate.try_begin() {
            let (w, gate) = (weak.clone(), gate.clone());
            let _ = slint::invoke_from_event_loop(move || {
                gate.finish();
                if let Some(win) = w.upgrade() {
                    win.invoke_refresh_requested();
                }
            });
        }
    }));
    c.request_refresh();
    c
}

#[cfg(feature = "file-dialog")]
fn pick_folder() -> String {
    rfd::FileDialog::new()
        .set_title("Папка проекта")
        .pick_folder()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(not(feature = "file-dialog"))]
fn pick_folder() -> String {
    String::new()
}

impl Controller {
    fn win(&self) -> Option<MainWindow> {
        self.win.upgrade()
    }

    fn show_error(&self, text: &str) {
        self.show_error_with_detail(text, "");
    }

    fn show_error_with_detail(&self, text: &str, detail: &str) {
        if let Some(w) = self.win() {
            w.set_error_text(text.into());
            w.set_error_detail(detail.into());
        }
    }

    /// Banner for a failed action: Russian reason, raw core message as muted detail.
    fn show_action_error(&self, prefix: &str, raw: &str) {
        let h = action_error(prefix, raw);
        self.show_error_with_detail(&h.text, h.detail.as_deref().unwrap_or(""));
    }

    fn dismiss_error(&self) {
        self.refresh_error.set(false);
        self.show_error("");
    }

    fn is_idle(&self) -> bool {
        self.mutations.get() == 0 && !self.refresh_in_flight.get() && !self.picking.get()
    }

    /// Applies every reply that has arrived (UI thread).
    pub fn drain(&self) {
        while let Ok(reply) = self.replies.try_recv() {
            self.apply(reply);
        }
    }

    /// Blocks until no backend work is outstanding, applying replies as they arrive.
    /// For tests and screenshots; the running app is driven by `replies_ready`.
    pub fn wait_idle(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            self.drain();
            if self.is_idle() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "backend did not become idle");
            if let Ok(reply) = self.replies.recv_timeout(std::time::Duration::from_millis(20)) {
                self.apply(reply);
            }
        }
    }

    fn submit(&self, cmd: Command) {
        self.mutations.set(self.mutations.get() + 1);
        if let Some(w) = self.win() {
            w.set_busy(true);
        }
        self.worker.submit(cmd);
    }

    fn finish_mutation(&self) {
        self.mutations.set(self.mutations.get().saturating_sub(1));
        if self.mutations.get() == 0 {
            if let Some(w) = self.win() {
                w.set_busy(false);
            }
        }
    }

    fn current_req(&self) -> RefreshReq {
        let n = self.nav.borrow();
        RefreshReq { project: n.project.clone(), task: if n.page_task { n.task.clone() } else { None } }
    }

    /// At most one refresh is in flight; requests made meanwhile collapse into one follow-up.
    pub fn request_refresh(&self) {
        if self.refresh_in_flight.get() {
            self.refresh_again.set(true);
            return;
        }
        self.refresh_in_flight.set(true);
        self.worker.submit(Command::Refresh(self.current_req()));
    }

    fn apply(&self, reply: Reply) {
        match reply {
            Reply::Refreshed(s) => self.apply_snapshot(*s),
            Reply::ProjectCreated(res) => {
                self.finish_mutation();
                match res {
                    Ok(p) => {
                        if let Some(w) = self.win() {
                            w.set_dialog_error("".into());
                            w.set_dialog_error_detail("".into());
                            w.set_dialog_open(false);
                            w.set_dialog_name("".into());
                            w.set_dialog_root("".into());
                        }
                        self.select_project(&p.id);
                    }
                    Err(e) => {
                        if let Some(w) = self.win() {
                            let h = humanize_error(&e.0);
                            let text = if h.detail.is_some() { h.text } else { e.0.clone() };
                            w.set_dialog_error(text.as_str().into());
                            w.set_dialog_error_detail(h.detail.unwrap_or_default().as_str().into());
                        }
                    }
                }
            }
            Reply::TaskCreated(res) => {
                self.finish_mutation();
                match res {
                    Ok(id) => self.open_task(&id),
                    Err(e) => self.show_action_error("Не удалось создать задачу", &e.0),
                }
            }
            Reply::Done(action, res) => {
                self.finish_mutation();
                if let Err(e) = res {
                    let what = match action {
                        Action::SendMessage => "Не удалось отправить сообщение",
                        Action::Answer => "Не удалось отправить ответ",
                        Action::Stop => "Не удалось остановить задачу",
                    };
                    self.show_action_error(what, &e.0);
                }
                self.request_refresh();
            }
            Reply::FolderPicked(path) => {
                self.picking.set(false);
                if !path.is_empty() {
                    if let Some(w) = self.win() {
                        w.set_dialog_root(path.as_str().into());
                    }
                }
            }
        }
    }

    fn browse(&self) {
        if self.picking.replace(true) {
            return;
        }
        let (picker, tx, wake) = (self.picker.clone(), self.reply_tx.clone(), self.wake.clone());
        let spawned = std::thread::Builder::new().name("folder-picker".into()).spawn(move || {
            let _ = tx.send(Reply::FolderPicked(picker()));
            wake();
        });
        if spawned.is_err() {
            self.picking.set(false);
        }
    }

    fn select_project(&self, id: &str) {
        {
            let mut n = self.nav.borrow_mut();
            n.project = Some(id.to_string());
            n.task = None;
            n.page_task = false;
            n.page_new_task = false;
        }
        self.request_refresh();
    }

    fn open_task(&self, id: &str) {
        {
            let mut n = self.nav.borrow_mut();
            n.task = Some(id.to_string());
            n.page_task = true;
            n.page_new_task = false;
        }
        self.reset_key.set(self.reset_key.get() + 1);
        self.feed.set_vec(vec![]);
        if let Some(w) = self.win() {
            // Show the page at once (title from the list row); the content arrives with the refresh.
            let title = self.tasks.iter().find(|t| t.id == id).map(|t| t.title);
            w.set_task_title(title.unwrap_or_default());
            w.set_question_visible(false);
            w.set_result_visible(false);
            w.set_task_stop_visible(false);
            w.set_task_reset_key(self.reset_key.get());
            w.set_page(Page::Task);
        }
        self.request_refresh();
    }

    fn open_new_task(&self) {
        {
            let mut n = self.nav.borrow_mut();
            n.page_new_task = true;
            n.page_task = false;
            n.task = None;
        }
        if let Some(w) = self.win() {
            w.set_page(Page::NewTask);
        }
        self.request_refresh();
    }

    fn back_to_project(&self) {
        {
            let mut n = self.nav.borrow_mut();
            n.page_new_task = false;
            n.page_task = false;
            n.task = None;
        }
        if let Some(w) = self.win() {
            w.set_page(Page::Project);
        }
        self.request_refresh();
    }

    fn create_project(&self, name: &str, root: &str) {
        if let Some(w) = self.win() {
            w.set_dialog_error("".into());
            w.set_dialog_error_detail("".into());
        }
        self.submit(Command::CreateProject { name: name.into(), root: root.into() });
    }

    fn create_task(&self, goal: &str) {
        let Some(project) = self.nav.borrow().project.clone() else { return };
        self.submit(Command::CreateTask { project, goal: goal.into() });
    }

    fn send_message(&self, text: &str) {
        let Some(task) = self.nav.borrow().task.clone() else { return };
        self.submit(Command::SendMessage { task, text: text.into() });
    }

    fn answer(&self, qid: &str, answer: &str) {
        let Some(task) = self.nav.borrow().task.clone() else { return };
        self.submit(Command::Answer { task, qid: qid.into(), answer: answer.into() });
    }

    fn stop(&self) {
        let Some(task) = self.nav.borrow().task.clone() else { return };
        self.submit(Command::Stop { task });
    }

    /// Pushes a fresh snapshot into the window (UI thread, no backend access).
    fn apply_snapshot(&self, s: Snapshot) {
        self.refresh_in_flight.set(false);
        let Some(win) = self.win() else { return };
        if s.req != self.current_req() {
            // The user navigated while this was loading: it describes a stale view.
            self.request_refresh();
            return;
        }
        {
            let mut n = self.nav.borrow_mut();
            if n.project != s.project {
                n.project = s.project.clone();
                n.task = None;
                n.page_task = false;
                n.page_new_task = false;
            }
        }
        let nav_project = self.nav.borrow().project.clone();
        sync_model(&self.projects, project_rows(&s.projects, nav_project.as_deref()).iter().map(to_project).collect());
        let nav_task = self.nav.borrow().task.clone();
        sync_model(&self.tasks, task_rows(&s.tasks, nav_task.as_deref(), now_secs()).iter().map(to_task).collect());

        let current = s.projects.iter().find(|p| Some(&p.id) == nav_project.as_ref());
        win.set_project_name(current.map(|p| p.name.as_str()).unwrap_or("").into());
        win.set_project_root(current.map(|p| p.root.as_str()).unwrap_or("").into());

        let (page_task, page_new) = {
            let n = self.nav.borrow();
            (n.page_task, n.page_new_task)
        };
        let mut page = if current.is_none() {
            Page::Empty
        } else if page_new {
            Page::NewTask
        } else {
            Page::Project
        };
        let mut error = (!s.errors.is_empty()).then(|| s.errors.join("\n"));
        if page_task && current.is_some() {
            match s.task {
                Some(Ok(view)) => {
                    page = Page::Task;
                    self.show_task(&win, &task_page(&view));
                }
                Some(Err(e)) => {
                    error = Some(format!("Не удалось открыть задачу: {e}"));
                    let mut n = self.nav.borrow_mut();
                    n.page_task = false;
                    n.task = None;
                }
                None => {}
            }
        }
        win.set_page(page);
        match error {
            Some(text) => {
                self.refresh_error.set(true);
                win.set_error_text(text.as_str().into());
                win.set_error_detail("".into());
            }
            None if self.refresh_error.replace(false) => {
                win.set_error_text("".into());
                win.set_error_detail("".into());
            }
            None => {}
        }
        if self.refresh_again.replace(false) {
            self.request_refresh();
        }
    }

    fn show_task(&self, win: &MainWindow, p: &TaskPageData) {
        win.set_task_key(p.id.as_str().into());
        win.set_task_title(p.title.as_str().into());
        win.set_task_status(status_kind(p.status));
        win.set_task_status_label(p.status_label.as_str().into());
        win.set_task_active(p.active);
        win.set_task_stop_visible(p.stop_visible);
        win.set_task_reset_key(self.reset_key.get());
        sync_model(&self.feed, p.feed.iter().map(to_feed).collect());
        match &p.question {
            Some(q) => {
                win.set_question_id(q.id.as_str().into());
                win.set_question_from(q.from.as_str().into());
                win.set_question_text(q.text.as_str().into());
                sync_model(&self.options, q.options.iter().map(|o| SharedString::from(o.as_str())).collect());
                win.set_question_visible(true);
            }
            None => {
                win.set_question_visible(false);
                sync_model(&self.options, vec![]);
            }
        }
        match &p.result {
            Some(r) => {
                win.set_result_text(r.text.as_str().into());
                sync_model(&self.checks, r.checks.iter().map(to_check).collect());
                win.set_result_visible(true);
            }
            None => {
                win.set_result_visible(false);
                sync_model(&self.checks, vec![]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_model_updates_in_place() {
        let m = VecModel::from(vec![1, 2, 3]);
        sync_model(&m, vec![1, 5]);
        assert_eq!(m.iter().collect::<Vec<_>>(), vec![1, 5]);
        sync_model(&m, vec![1, 5, 7, 8]);
        assert_eq!(m.row_count(), 4);
    }

    #[test]
    fn status_mapping_is_total() {
        assert_eq!(status_kind(UiStatus::Okay), StatusKind::Okay);
        assert_eq!(status_kind(UiStatus::Warning), StatusKind::Warning);
    }
}
