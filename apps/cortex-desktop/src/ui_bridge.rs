//! Glue between `Backend` + presenter rows and the Slint `MainWindow`.
//! Holds only UI navigation state; every decision about what to show comes from `presenter`.

use crate::fake_backend::now_secs;
use crate::presenter::*;
use crate::view_model::Backend;
use crate::{
    CheckRow, FeedKind, FeedRow, MainWindow, Page, ProjectRow, StatusKind, TaskRow,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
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

pub struct Controller {
    win: Weak<MainWindow>,
    backend: Arc<dyn Backend>,
    nav: RefCell<Nav>,
    reset_key: Cell<i32>,
    projects: Rc<VecModel<ProjectRow>>,
    tasks: Rc<VecModel<TaskRow>>,
    feed: Rc<VecModel<FeedRow>>,
    options: Rc<VecModel<SharedString>>,
    checks: Rc<VecModel<CheckRow>>,
}

/// Wires models, callbacks and backend notifications to `win`, then does the first refresh.
pub fn attach(win: &MainWindow, backend: Arc<dyn Backend>) -> Rc<Controller> {
    let c = Rc::new(Controller {
        win: win.as_weak(),
        backend: backend.clone(),
        nav: RefCell::new(Nav::default()),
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
    win.on_refresh_requested(move || cc.refresh());
    win.on_browse_folder(|| pick_folder().into());

    // Backend -> UI thread.
    let weak = win.as_weak();
    backend.subscribe(Box::new(move || {
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = w.upgrade() {
                win.invoke_refresh_requested();
            }
        });
    }));
    c.refresh();
    c
}

#[cfg(feature = "file-dialog")]
fn pick_folder() -> String {
    rfd::FileDialog::new()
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

    fn report(&self, what: &str, e: impl std::fmt::Display) {
        eprintln!("cortex-desktop: {what}: {e}");
    }

    fn select_project(&self, id: &str) {
        {
            let mut n = self.nav.borrow_mut();
            n.project = Some(id.to_string());
            n.task = None;
            n.page_task = false;
            n.page_new_task = false;
        }
        self.refresh();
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
        self.refresh();
    }

    fn open_new_task(&self) {
        {
            let mut n = self.nav.borrow_mut();
            n.page_new_task = true;
            n.page_task = false;
            n.task = None;
        }
        self.refresh();
    }

    fn back_to_project(&self) {
        {
            let mut n = self.nav.borrow_mut();
            n.page_new_task = false;
            n.page_task = false;
            n.task = None;
        }
        self.refresh();
    }

    fn create_project(&self, name: &str, root: &str) {
        match self.backend.create_project(name, root) {
            Ok(p) => {
                if let Some(w) = self.win() {
                    w.set_dialog_error("".into());
                    w.set_dialog_open(false);
                }
                self.select_project(&p.id);
            }
            Err(e) => {
                if let Some(w) = self.win() {
                    w.set_dialog_error(e.0.as_str().into());
                }
            }
        }
    }

    fn create_task(&self, goal: &str) {
        let Some(project) = self.nav.borrow().project.clone() else { return };
        match self.backend.create_task(&project, goal) {
            Ok(id) => self.open_task(&id),
            Err(e) => self.report("create_task", e),
        }
    }

    fn send_message(&self, text: &str) {
        let Some(task) = self.nav.borrow().task.clone() else { return };
        if let Err(e) = self.backend.send_message(&task, text) {
            self.report("send_message", e);
        }
        self.refresh();
    }

    fn answer(&self, qid: &str, answer: &str) {
        let Some(task) = self.nav.borrow().task.clone() else { return };
        if let Err(e) = self.backend.answer_question(&task, qid, answer) {
            self.report("answer_question", e);
        }
        self.refresh();
    }

    fn stop(&self) {
        let Some(task) = self.nav.borrow().task.clone() else { return };
        if let Err(e) = self.backend.stop_task(&task) {
            self.report("stop_task", e);
        }
        self.refresh();
    }

    /// Re-reads everything visible from the backend and pushes it into the window.
    pub fn refresh(&self) {
        let Some(win) = self.win() else { return };
        let projects = self.backend.list_projects().unwrap_or_else(|e| {
            self.report("list_projects", e);
            vec![]
        });
        {
            let mut n = self.nav.borrow_mut();
            let valid = n.project.as_ref().is_some_and(|id| projects.iter().any(|p| &p.id == id));
            if !valid {
                n.project = projects.first().map(|p| p.id.clone());
                n.task = None;
                n.page_task = false;
                n.page_new_task = false;
            }
        }
        let nav_project = self.nav.borrow().project.clone();
        sync_model(&self.projects, project_rows(&projects, nav_project.as_deref()).iter().map(to_project).collect());

        let tasks = match &nav_project {
            Some(p) => self.backend.list_tasks(p).unwrap_or_default(),
            None => vec![],
        };
        let nav_task = self.nav.borrow().task.clone();
        sync_model(&self.tasks, task_rows(&tasks, nav_task.as_deref(), now_secs()).iter().map(to_task).collect());

        let current = projects.iter().find(|p| Some(&p.id) == nav_project.as_ref());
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
        if page_task && current.is_some() {
            match nav_task.as_deref().map(|t| self.backend.task_view(t)) {
                Some(Ok(view)) => {
                    page = Page::Task;
                    self.show_task(&win, &task_page(&view));
                }
                Some(Err(e)) => {
                    self.report("task_view", e);
                    let mut n = self.nav.borrow_mut();
                    n.page_task = false;
                    n.task = None;
                }
                None => {}
            }
        }
        win.set_page(page);
    }

    fn show_task(&self, win: &MainWindow, p: &TaskPageData) {
        win.set_task_key(p.id.as_str().into());
        win.set_task_title(p.title.as_str().into());
        win.set_task_status(status_kind(p.status));
        win.set_task_status_label(p.status_label.as_str().into());
        win.set_task_active(p.active);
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
