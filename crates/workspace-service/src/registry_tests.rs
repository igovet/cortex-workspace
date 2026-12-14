use super::*;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    process::Command,
};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0.join("state"), fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn fixture() -> (Scratch, Arc<Service>) {
    let path = std::env::temp_dir().join(identity().unwrap());
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let root = Scratch(path.canonicalize().unwrap());
    let service = Service::bind(Config {
        runtime_dir: root.0.join("run"),
        state_dir: root.0.join("state"),
        allowed_root: root.0.clone(),
        launch: LaunchSpec::bare(),
        request_timeout: Duration::from_secs(5),
        shutdown_timeout: Duration::from_secs(2),
        event_capacity: 16,
    })
    .await
    .unwrap();
    (root, service)
}

async fn register(service: &Service, path: &Path) -> String {
    service
        .register_folder(path, "Project", true)
        .await
        .unwrap()["projectId"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn linked_checkout_is_busy_without_false_activation_or_supervisor_churn() {
    let (root, service) = fixture().await;
    let main = root.0.join("main");
    let linked = root.0.join("linked");
    fs::create_dir(&main).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
        vec!["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    ] {
        assert!(Command::new("git")
            .current_dir(&main)
            .args(args)
            .env("HOME", &root.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap()
            .status
            .success());
    }
    let a = register(&service, &main).await;
    let b = register(&service, &linked).await;
    let other = register(&service, &root.0.join("other")).await;
    assert_ne!(a, b);
    service.activate(&a).await.unwrap();
    assert_eq!(
        service.activate(&b).await.unwrap_err().to_string(),
        "scheduler_owner_busy"
    );
    let status = service.project_status(&b).await.unwrap();
    assert_eq!(status["ready"], false);
    assert_eq!(status["reason"], "scheduler_owner_busy");
    assert!(service.projects().await[1]["activation"].is_object());
    service
        .state
        .lock()
        .await
        .failures
        .get_mut(&b)
        .unwrap()
        .retry_at = tokio::time::Instant::now();
    assert!(!service.recover().await);
    service.activate(&other).await.unwrap();
    assert_eq!(service.project_status(&other).await.unwrap()["ready"], true);
    service.remove(&a).await.unwrap();
    assert!(!service.recover().await);
    assert_eq!(register(&service, &main).await, a);
    assert_eq!(
        service
            .start_runtime(&a, Path::new(native_recovery::SYSTEM_PROC), true)
            .await
            .unwrap_err()
            .to_string(),
        "project_inactive"
    );
    assert!(service.projects().await[2]["activation"].is_null());
    assert_eq!(service.activate(&a).await.unwrap()["alreadyActive"], true);
    assert_eq!(service.project_status(&a).await.unwrap()["ready"], true);
    assert_eq!(service.state.lock().await.native.len(), 2);
    service.stop().await.unwrap();
}

#[tokio::test]
async fn registry_publication_outlives_caller_and_keeps_state_readable() {
    let (root, service) = fixture().await;
    let id = register(&service, &root.0.join("p")).await;
    let (started, observed) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let writer = service.clone();
    let job = tokio::spawn(async move {
        writer
            .edit_registry(None, move |projects| {
                projects[0].display_name = "Updated".into();
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    observed.await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), service.projects())
            .await
            .unwrap()[0]["displayName"],
        "Project"
    );
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    let _guard = service.registry_writer.lock().await;
    assert_eq!(service.projects().await[0]["displayName"], "Updated");
    let disk = local::read_registry(&root.0.join("state/projects.json")).unwrap();
    assert_eq!(disk[0].display_name, "Updated");
    assert_eq!(disk[0].project_id, id);
    drop(_guard);
    service.stop().await.unwrap();
}

#[tokio::test]
async fn concurrent_registry_mutations_preserve_distinct_registrations() {
    let (root, service) = fixture().await;
    let (a, b) = (root.0.join("one"), root.0.join("two"));
    let (first, second) = tokio::join!(register(&service, &a), register(&service, &b));
    let (rename, remove) = tokio::join!(service.rename(&first, "Renamed"), service.remove(&second));
    rename.unwrap();
    remove.unwrap();
    let current = service.projects().await;
    assert_eq!(current.as_array().unwrap().len(), 1);
    assert_eq!(current[0]["displayName"], "Renamed");
    assert_eq!(register(&service, &b).await, second);
    assert_eq!(
        service.projects().await,
        json!(local::read_registry(&root.0.join("state/projects.json")).unwrap())
    );
    service.stop().await.unwrap();
}

#[tokio::test]
async fn published_registry_is_reconciled_when_directory_sync_open_fails() {
    let (root, service) = fixture().await;
    let id = register(&service, &root.0.join("one")).await;
    let directory = root.0.join("state");
    // The owner can rename inside this directory, but cannot open it for reading.
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o300)).unwrap();
    let readable = fs::File::open(&directory).is_ok();
    let result = service.rename(&id, "Published").await;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    if readable {
        // A privileged fixture cannot exercise a permission failure.
        result.unwrap();
    } else {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
    assert_eq!(service.projects().await[0]["displayName"], "Published");
    assert_eq!(
        local::read_registry(&directory.join("projects.json")).unwrap()[0].display_name,
        "Published"
    );
    service.rename(&id, "Next").await.unwrap();
    service.stop().await.unwrap();
}
