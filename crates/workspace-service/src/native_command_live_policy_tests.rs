use super::{tests::*, *};
#[test]
fn denial_expansion_matches_the_oracle_path_patterns() {
    for (path, pattern, expected) in [
        ("src/a.rs", "**/*.rs", true),
        ("src/a.rs", "src", true),
        ("src", "src/**", true),
        ("a/x/y", "a/*", true),
        ("routes/[locale]/a", "routes/[locale]", true),
        ("a/z", "a/[xy]", false),
        ("a/x", "a/[xy]", true),
        ("a/z", "a/[!xy]", true),
        ("literal[", "literal[", true),
        ("abc", "z*", false),
        ("a", "**/*", true),
    ] {
        assert_eq!(policy::matches(path, pattern), expected, "{path} {pattern}");
    }
    let f = Fixture::new();
    let root = f.root();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/no.txt"), "no").unwrap();
    let found = policy::expand(&root, &[root.join("**/*.txt")]).unwrap();
    assert_eq!(found, vec![root.join("src/no.txt")]);
}

#[test]
fn linked_worktree_git_dirs_are_read_from_the_common_git_files() {
    let f = Fixture::new();
    let main = f.0.join("main");
    let linked = f.0.join("linked");
    let admin = main.join(".git/worktrees/linked");
    fs::create_dir_all(&admin).unwrap();
    fs::create_dir(&linked).unwrap();
    fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )
    .unwrap();
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    let dirs = policy::parsed_git_dirs(&linked).unwrap();
    assert_eq!(
        dirs,
        vec![
            admin.canonicalize().unwrap(),
            main.join(".git").canonicalize().unwrap()
        ]
    );
    fs::write(linked.join(".git"), "not a pointer").unwrap();
    assert!(policy::parsed_git_dirs(&linked).is_err());
}

#[test]
fn git_dirs_are_cached_per_checkout_and_invalidated_by_head_or_config_change() {
    let f = Fixture::new();
    let root = f.0.join("repo");
    fs::create_dir(&root).unwrap();
    let init = std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .arg(&root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(init.success());
    let resolutions = || policy::GIT_DIRS_RESOLUTIONS.with(|n| n.get());
    let before = resolutions();
    let first = policy::git_dirs(&root).unwrap();
    assert_eq!(resolutions(), before + 1);
    // Unchanged checkout: no new git process, same answer.
    for _ in 0..5 {
        assert_eq!(policy::git_dirs(&root).unwrap(), first);
    }
    assert_eq!(resolutions(), before + 1);
    // A config change invalidates (size and mtime move).
    let config = root.join(".git/config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("[x]\n\ty = 1\n");
    fs::write(&config, text).unwrap();
    assert_eq!(policy::git_dirs(&root).unwrap(), first);
    assert_eq!(resolutions(), before + 2);
    // So does a HEAD change.
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/other-branch\n").unwrap();
    assert_eq!(policy::git_dirs(&root).unwrap(), first);
    assert_eq!(resolutions(), before + 3);
    // A removed git directory fails closed instead of serving the stale answer.
    fs::remove_dir_all(root.join(".git")).unwrap();
    assert!(policy::git_dirs(&root).unwrap().is_empty());
}

#[tokio::test]
async fn read_only_command_records_an_empty_complete_change_set_without_listing_or_hashing() {
    use crate::native_change_set::{Before, Launch};
    let f = Fixture::new();
    let root = f.0.join("ro");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), "a").unwrap();
    // The read-only start: no digest, no listing (the `execute` flag is `!readonly`).
    let observed = Before::start(Launch::default(), root.clone(), async { None }, false)
        .finish()
        .await;
    assert!(observed.digest.is_none() && observed.listing.is_none() && observed.touched.is_none());
    assert_eq!(observed.meta["before_observation"], "none");
    assert!(observed.meta.get("before_observation_ms").is_none());
    // Settled without any listing, a read-only profile's record is complete and empty.
    let record = crate::native_change_set::unchanged("read_only");
    assert_eq!(record["changed_paths"], serde_json::json!([]));
    assert_eq!(record["changed_paths_complete"], true);
}

/// Micro-benchmark (run with `--ignored --nocapture`): the git child wait of a trivial
/// query, event-driven (`query`) against the former 10 ms polling loop, and the git
/// directories of a checkout with the cache against a forced resolution.
#[test]
#[ignore]
fn trivial_command_latency_event_driven_wait_and_git_dirs_cache() {
    let f = Fixture::new();
    let root = f.0.join("bench");
    fs::create_dir(&root).unwrap();
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "-q"])
            .arg(&root)
            .status()
            .unwrap()
            .success()
    );
    let n = 40u32;
    let timed = |mut one: Box<dyn FnMut()>| {
        let start = std::time::Instant::now();
        for _ in 0..n {
            one();
        }
        start.elapsed() / n
    };
    let event = timed(Box::new(|| {
        let mut c = std::process::Command::new("/bin/true");
        let mut spool = cortex_core::project_tmp::anonymous_spool().unwrap();
        let mut child = c.stdout(spool.try_clone().unwrap()).spawn().unwrap();
        let watch = crate::native_command_supervisor::ExitWatch::new(child.id());
        while child.try_wait().unwrap().is_none() {
            watch.wait(Duration::from_millis(10));
        }
        let _ = &mut spool;
    }));
    let polled = timed(Box::new(|| {
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        while child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }));
    let cached = timed(Box::new({
        let root = root.clone();
        move || {
            policy::git_dirs(&root).unwrap();
        }
    }));
    let uncached = timed(Box::new({
        let root = root.clone();
        move || {
            policy::git_dirs(&root).unwrap();
            let config = root.join(".git/config");
            let text = fs::read_to_string(&config).unwrap();
            fs::write(&config, format!("{text}#\n")).unwrap();
        }
    }));
    eprintln!("child wait: event-driven {event:?} vs 10 ms poll {polled:?}");
    eprintln!("git_dirs: cached {cached:?} vs invalidated each call {uncached:?}");
}
