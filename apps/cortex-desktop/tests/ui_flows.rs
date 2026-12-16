//! Key UI flows against the fake backend, driven through Slint's testing backend.

use cortex_desktop::fake_backend::FakeBackend;
use cortex_desktop::view_model::{Backend, TaskState};
use cortex_desktop::{ui_bridge, FeedKind, MainWindow, Page};
use slint::Model;
use std::sync::Arc;

fn setup(backend: Arc<FakeBackend>) -> (MainWindow, Arc<FakeBackend>, std::rc::Rc<ui_bridge::Controller>) {
    i_slint_backend_testing::init_no_event_loop();
    let win = MainWindow::new().unwrap();
    let c = ui_bridge::attach(&win, backend.clone());
    (win, backend, c)
}

#[test]
fn empty_backend_shows_empty_state_then_create_project() {
    let (win, backend, _c) = setup(Arc::new(FakeBackend::empty()));
    assert_eq!(win.get_page(), Page::Empty);
    win.set_dialog_open(true);
    win.invoke_create_project("".into(), "/x".into());
    assert!(win.get_dialog_open(), "validation error keeps the dialog open");
    assert!(!win.get_dialog_error().is_empty());
    win.invoke_create_project("Демо".into(), "/tmp/demo".into());
    assert!(!win.get_dialog_open());
    assert_eq!(win.get_page(), Page::Project);
    assert_eq!(win.get_project_name(), "Демо");
    assert_eq!(win.get_projects().row_count(), 1);
    assert_eq!(backend.list_projects().unwrap().len(), 1);
}

#[test]
fn create_task_opens_conversation() {
    let (win, backend, _c) = setup(Arc::new(FakeBackend::demo_static()));
    assert_eq!(win.get_page(), Page::Project);
    assert_eq!(win.get_tasks().row_count(), 3);
    win.invoke_open_new_task();
    assert_eq!(win.get_page(), Page::NewTask);
    win.invoke_create_task("Сделай отчёт".into());
    assert_eq!(win.get_page(), Page::Task);
    assert_eq!(win.get_task_title(), "Сделай отчёт");
    assert_eq!(win.get_feed().row_data(0).unwrap().kind, FeedKind::Owner);
    assert_eq!(win.get_tasks().row_count(), 4);
    assert!(win.get_task_active());
    win.invoke_back_to_project();
    assert_eq!(win.get_page(), Page::Project);
    let _ = backend;
}

#[test]
fn answer_question_and_send_message_and_stop() {
    let (win, backend, _c) = setup(Arc::new(FakeBackend::demo_static()));
    win.invoke_open_task("t_1".into());
    assert_eq!(win.get_page(), Page::Task);
    assert!(win.get_question_visible());
    assert_eq!(win.get_question_options().row_count(), 3);
    let feed_before = win.get_feed().row_count();

    win.invoke_answer_question("t_1_wrong".into(), "x".into());
    assert!(win.get_question_visible(), "stale question id is rejected");

    win.invoke_answer_question("q_1".into(), "В конфиге".into());
    assert!(!win.get_question_visible());
    assert_eq!(win.get_question_options().row_count(), 0);
    assert_eq!(win.get_feed().row_count(), feed_before + 1);
    assert_eq!(backend.task_view("t_1").unwrap().state, TaskState::Executing);

    win.invoke_send_message("Добавь тесты".into());
    assert_eq!(win.get_feed().row_count(), feed_before + 2);

    win.invoke_stop_task();
    assert!(!win.get_task_active());
    assert_eq!(win.get_task_status_label(), "Отменена");
}

#[test]
fn completed_task_shows_result_and_checks() {
    let (win, _b, _c) = setup(Arc::new(FakeBackend::demo_static()));
    win.invoke_open_task("t_2".into());
    assert!(win.get_result_visible());
    assert_eq!(win.get_result_checks().row_count(), 3);
    assert!(!win.get_question_visible());
}

#[test]
fn backend_notification_requested_refresh_picks_up_changes() {
    let (win, backend, _c) = setup(Arc::new(FakeBackend::demo_static()));
    win.invoke_open_task("t_3".into());
    let n = win.get_feed().row_count();
    backend.send_message("t_3", "ещё раз").unwrap();
    win.invoke_refresh_requested();
    assert_eq!(win.get_feed().row_count(), n + 1);
}
