//! `AppBackend` over a real `App` in a temporary data home (never the owner's real one).
//! No task is started here: the seeded config would launch real engines.

use cortex_desktop::app_backend::AppBackend;
use cortex_desktop::view_model::Backend;
use cortex_store::Home;

fn backend() -> (AppBackend, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let app = cortex_app::App::open(Home::new(home.path())).expect("open app");
    (AppBackend::new(app), home)
}

#[test]
fn create_project_validates_the_folder_and_lists_the_result() {
    let (b, _home) = backend();
    assert!(b.list_projects().unwrap().is_empty());
    let err = b.create_project("Нет папки", "/definitely/not/here").unwrap_err();
    assert!(!err.0.is_empty(), "validation error is surfaced as text");
    assert!(b.list_projects().unwrap().is_empty());

    let dir = tempfile::tempdir().unwrap();
    let p = b.create_project("Проект", dir.path().to_str().unwrap()).unwrap();
    assert_eq!(p.name, "Проект");
    assert_eq!(b.list_projects().unwrap(), vec![p.clone()]);
    assert!(b.list_tasks(&p.id).unwrap().is_empty());
}

#[test]
fn notifications_reach_subscribers_and_bad_ids_are_errors() {
    let (b, _home) = backend();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    b.subscribe(Box::new(move || {
        h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    let dir = tempfile::tempdir().unwrap();
    b.create_project("P", dir.path().to_str().unwrap()).unwrap();
    assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    assert!(b.task_view("t_unknown").is_err());
    assert!(b.list_tasks("not a valid id!").is_err());
    assert!(b.stop_task("t_unknown").is_err());
}
