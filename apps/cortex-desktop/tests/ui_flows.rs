//! Key UI flows against fake backends, driven through Slint's testing backend.
//! Backend calls run on the worker thread; tests wait for the controller to go idle.

use cortex_desktop::dispatch::testing::SlowBackend;
use cortex_desktop::fake_backend::FakeBackend;
use cortex_desktop::view_model::*;
use cortex_desktop::{ui_bridge, FeedKind, MainWindow, Page};
use slint::Model;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Ctl = std::rc::Rc<ui_bridge::Controller>;

fn setup_with(backend: Arc<dyn Backend>) -> (MainWindow, Ctl) {
    i_slint_backend_testing::init_no_event_loop();
    let win = MainWindow::new().unwrap();
    let c = ui_bridge::attach(&win, backend);
    c.wait_idle();
    (win, c)
}

fn setup(backend: Arc<FakeBackend>) -> (MainWindow, Arc<FakeBackend>, Ctl) {
    let (win, c) = setup_with(backend.clone());
    (win, backend, c)
}

#[test]
fn empty_backend_shows_empty_state_then_create_project() {
    let (win, backend, c) = setup(Arc::new(FakeBackend::empty()));
    assert_eq!(win.get_page(), Page::Empty);
    win.set_dialog_open(true);
    win.invoke_create_project("".into(), "/x".into());
    c.wait_idle();
    assert!(win.get_dialog_open(), "validation error keeps the dialog open");
    assert!(!win.get_dialog_error().is_empty());
    assert!(!win.get_busy());
    win.set_dialog_name("Демо".into());
    win.set_dialog_root("/tmp/demo".into());
    win.invoke_create_project("Демо".into(), "/tmp/demo".into());
    c.wait_idle();
    assert!(!win.get_dialog_open());
    assert!(win.get_dialog_error().is_empty());
    assert_eq!(win.get_dialog_name(), "", "dialog fields are cleared after success");
    assert_eq!(win.get_page(), Page::Project);
    assert_eq!(win.get_project_name(), "Демо");
    assert_eq!(win.get_projects().row_count(), 1);
    assert_eq!(backend.list_projects().unwrap().len(), 1);
}

#[test]
fn create_task_opens_conversation() {
    let (win, backend, c) = setup(Arc::new(FakeBackend::demo_static()));
    assert_eq!(win.get_page(), Page::Project);
    assert_eq!(win.get_tasks().row_count(), 3);
    win.invoke_open_new_task();
    c.wait_idle();
    assert_eq!(win.get_page(), Page::NewTask);
    win.invoke_create_task("Сделай отчёт".into());
    c.wait_idle();
    assert_eq!(win.get_page(), Page::Task);
    assert_eq!(win.get_task_title(), "Сделай отчёт");
    assert_eq!(win.get_feed().row_data(0).unwrap().kind, FeedKind::Owner);
    assert_eq!(win.get_tasks().row_count(), 4);
    assert!(win.get_task_active());
    win.invoke_back_to_project();
    c.wait_idle();
    assert_eq!(win.get_page(), Page::Project);
    let _ = backend;
}

#[test]
fn answer_question_and_send_message_and_stop() {
    let (win, backend, c) = setup(Arc::new(FakeBackend::demo_static()));
    win.invoke_open_task("t_1".into());
    c.wait_idle();
    assert_eq!(win.get_page(), Page::Task);
    assert!(win.get_question_visible());
    assert_eq!(win.get_question_options().row_count(), 3);
    let feed_before = win.get_feed().row_count();

    win.invoke_answer_question("t_1_wrong".into(), "x".into());
    c.wait_idle();
    assert!(win.get_question_visible(), "stale question id is rejected");
    assert!(!win.get_error_text().is_empty(), "the failure is shown in the banner");
    win.invoke_dismiss_error();
    assert!(win.get_error_text().is_empty());

    win.invoke_answer_question("q_1".into(), "В конфиге".into());
    c.wait_idle();
    assert!(!win.get_question_visible());
    assert_eq!(win.get_question_options().row_count(), 0);
    assert_eq!(win.get_feed().row_count(), feed_before + 1);
    assert_eq!(backend.task_view("t_1").unwrap().state, TaskState::Executing);

    win.invoke_send_message("Добавь тесты".into());
    c.wait_idle();
    assert_eq!(win.get_feed().row_count(), feed_before + 2);

    win.invoke_stop_task();
    c.wait_idle();
    assert!(!win.get_task_active());
    assert_eq!(win.get_task_status_label(), "Отменена");
}

#[test]
fn completed_task_shows_result_and_checks() {
    let (win, _b, c) = setup(Arc::new(FakeBackend::demo_static()));
    win.invoke_open_task("t_2".into());
    c.wait_idle();
    assert!(win.get_result_visible());
    assert_eq!(win.get_result_checks().row_count(), 3);
    assert!(!win.get_question_visible());
    assert!(!win.get_task_stop_visible(), "no stop button on a finished task");
}

#[test]
fn stop_button_is_visible_only_while_the_task_is_unfinished() {
    let (win, b, c) = setup(Arc::new(FakeBackend::demo_static()));
    win.invoke_open_task("t_1".into());
    c.wait_idle();
    assert!(win.get_task_stop_visible());
    b.stop_task("t_1").unwrap();
    win.invoke_refresh_requested();
    c.wait_idle();
    assert!(!win.get_task_stop_visible());
}

#[test]
fn action_errors_are_russian_with_raw_detail_in_the_banner() {
    let (win, _b, c) = setup(Arc::new(FakeBackend::demo_static()));
    win.invoke_open_task("t_1".into());
    c.wait_idle();
    win.invoke_answer_question("stale".into(), "x".into());
    c.wait_idle();
    assert!(win.get_error_text().starts_with("Не удалось отправить ответ"));
}

#[test]
fn backend_notification_requested_refresh_picks_up_changes() {
    let (win, backend, c) = setup(Arc::new(FakeBackend::demo_static()));
    win.invoke_open_task("t_3".into());
    c.wait_idle();
    let n = win.get_feed().row_count();
    backend.send_message("t_3", "ещё раз").unwrap();
    win.invoke_refresh_requested();
    c.wait_idle();
    assert_eq!(win.get_feed().row_count(), n + 1);
}

#[test]
fn ui_calls_return_immediately_while_a_slow_backend_works() {
    let slow = Arc::new(SlowBackend::new(FakeBackend::demo_static(), Duration::from_millis(150)));
    let (win, c) = setup_with(slow.clone());
    win.invoke_open_task("t_3".into());
    c.wait_idle();

    let started = Instant::now();
    win.invoke_send_message("медленно".into());
    win.invoke_send_message("ещё".into());
    win.invoke_stop_task();
    assert!(started.elapsed() < Duration::from_millis(100), "UI thread is not blocked by the backend");
    assert!(win.get_busy(), "buttons show the pending state");
    c.wait_idle();
    assert!(!win.get_busy());
    let me = std::thread::current().id();
    assert!(slow.threads.lock().unwrap().iter().all(|t| *t != me), "backend never runs on the UI thread");
}

#[test]
fn refresh_notifications_are_coalesced_to_one_in_flight() {
    let slow = Arc::new(SlowBackend::new(FakeBackend::demo_static(), Duration::from_millis(40)));
    let (win, c) = setup_with(slow.clone());
    let before = slow.calls.load(std::sync::atomic::Ordering::SeqCst);
    for _ in 0..20 {
        win.invoke_refresh_requested();
    }
    c.wait_idle();
    let calls = slow.calls.load(std::sync::atomic::Ordering::SeqCst) - before;
    // One refresh = list_projects + list_tasks (2 calls); a burst costs at most two refreshes.
    assert!(calls <= 4, "burst of 20 notifications caused {calls} backend calls");
    assert!(calls >= 2);
}

#[test]
fn failing_backend_shows_banner_and_keeps_ui_alive() {
    struct Failing(FakeBackend);
    impl Backend for Failing {
        fn list_projects(&self) -> BackendResult<Vec<ProjectItem>> {
            self.0.list_projects()
        }
        fn create_project(&self, n: &str, r: &str) -> BackendResult<ProjectItem> {
            self.0.create_project(n, r)
        }
        fn list_tasks(&self, p: &str) -> BackendResult<Vec<TaskItem>> {
            self.0.list_tasks(p)
        }
        fn create_task(&self, _: &str, _: &str) -> BackendResult<TaskId> {
            Err(BackendError("движок не найден".into()))
        }
        fn task_view(&self, t: &str) -> BackendResult<TaskView> {
            self.0.task_view(t)
        }
        fn send_message(&self, t: &str, x: &str) -> BackendResult<()> {
            self.0.send_message(t, x)
        }
        fn answer_question(&self, t: &str, q: &str, a: &str) -> BackendResult<()> {
            self.0.answer_question(t, q, a)
        }
        fn stop_task(&self, t: &str) -> BackendResult<()> {
            self.0.stop_task(t)
        }
        fn subscribe(&self, n: Box<dyn Fn() + Send + Sync>) {
            self.0.subscribe(n)
        }
    }
    let (win, c) = setup_with(Arc::new(Failing(FakeBackend::demo_static())));
    win.invoke_open_new_task();
    c.wait_idle();
    win.invoke_create_task("цель".into());
    c.wait_idle();
    assert_eq!(win.get_page(), Page::NewTask, "stays on the form so the text is not lost");
    assert!(win.get_error_text().contains("движок не найден"));
    assert!(!win.get_busy());
}

#[test]
fn folder_picker_result_fills_the_dialog_without_blocking() {
    i_slint_backend_testing::init_no_event_loop();
    let win = MainWindow::new().unwrap();
    let picker: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(|| {
        std::thread::sleep(Duration::from_millis(100));
        "/tmp/picked".to_string()
    });
    let c = ui_bridge::attach_with(&win, Arc::new(FakeBackend::empty()), picker);
    c.wait_idle();
    win.set_dialog_open(true);
    let started = Instant::now();
    win.invoke_browse_folder();
    assert!(started.elapsed() < Duration::from_millis(50));
    c.wait_idle();
    assert_eq!(win.get_dialog_root(), "/tmp/picked");
}
