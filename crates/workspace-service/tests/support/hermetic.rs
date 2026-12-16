//! Linked into every test process: before `main` (so before any thread exists) the process
//! gets a private HOME and XDG tree, so no test can read or write the owner's own state
//! (`~/.local/state/cortex-workspace*`, `~/.config`, the runtime directory).
#![allow(dead_code)]

pub fn is_private_home(path: &std::path::Path) -> bool {
    path.parent() == Some(std::env::temp_dir().as_path())
        && path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"cw-test-home-"))
}

/// Keep the executable's writable descriptor out of the multithreaded test
/// process. A sibling test can fork while that descriptor is open and retain
/// it until exec, even with CLOEXEC, making the fixture temporarily ETXTBSY.
pub fn write_fixture_program(path: &std::path::Path, script: &str) {
    use std::{
        io::Write,
        os::unix::fs::PermissionsExt,
        process::{Command, Stdio},
    };

    let mut writer = Command::new("/usr/bin/tee")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start executable fixture writer");
    let written = writer.stdin.take().unwrap().write_all(script.as_bytes());
    let status = writer.wait().expect("wait for executable fixture writer");
    written.expect("write executable fixture");
    assert!(status.success(), "executable fixture writer: {status}");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .expect("mark fixture executable");
}

extern "C" fn private_home() {
    // Only the cargo-run test process itself. A peer the test starts with a cleared
    // environment is not cargo-run; one that inherits keeps its parent's private home.
    if std::env::var_os("CARGO_MANIFEST_DIR").is_none()
        || std::env::var_os("HOME").is_some_and(|h| is_private_home(std::path::Path::new(&h)))
    {
        return;
    }
    unsafe {
        // Keep the owner's cache locations (names only; nothing is read or written there)
        // so a fixture needing a short disk-backed root outside every project can still
        // find `~/.cache/cortex-scratch` (see `scratch.rs`).
        for (key, real) in [
            ("HOME", "CORTEX_TEST_REAL_HOME"),
            ("XDG_CACHE_HOME", "CORTEX_TEST_REAL_XDG_CACHE_HOME"),
        ] {
            if let Some(value) = std::env::var_os(key) {
                if std::env::var_os(real).is_none() {
                    std::env::set_var(real, value);
                }
            }
        }
        let mut template = std::env::temp_dir()
            .join("cw-test-home-XXXXXX")
            .into_os_string()
            .into_encoded_bytes();
        template.push(0);
        let dir = libc::mkdtemp(template.as_mut_ptr().cast());
        if dir.is_null() {
            libc::abort();
        }
        let base = std::ffi::CStr::from_ptr(dir).to_str().unwrap().to_owned();
        for (key, leaf) in [
            ("HOME", ""),
            ("XDG_CONFIG_HOME", "/config"),
            ("XDG_STATE_HOME", "/state"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_CACHE_HOME", "/cache"),
            ("XDG_RUNTIME_DIR", "/run"),
        ] {
            let path = format!("{base}{leaf}");
            if !leaf.is_empty() {
                std::fs::create_dir(&path).unwrap();
                std::fs::set_permissions(
                    &path,
                    std::os::unix::fs::PermissionsExt::from_mode(0o700),
                )
                .unwrap();
            }
            std::env::set_var(key, path);
        }
        // The service under test shares the host-wide heavy-command slots with the real
        // Cortex service, the verifier that runs this suite and every other test process
        // of this user (an abstract-socket lock per user). A busy host then queued the
        // fixture's own verification command behind unrelated builds, so it never started.
        // A private admission namespace keeps the fixture's slots its own; the host memory
        // and pressure gates still apply.
        if std::env::var_os("CORTEX_RESOURCE_NAMESPACE").is_none() {
            std::env::set_var(
                "CORTEX_RESOURCE_NAMESPACE",
                format!("test.{}", std::process::id()),
            );
        }
        // The transfer regression deliberately occupies the only handshake
        // slot. Unconfigured services now admit starts by CPU and memory.
        if std::env::var_os("CORTEX_TRANSFER_TECHNICAL_START_DELAY").is_some() {
            std::env::set_var("CORTEX_ENGINE_START_SLOTS", "1");
        }
        // The admission gates also read the host's memory stalls, available memory and CPU
        // pressure. On a machine that is building or swapping they hold engine starts and
        // commands for as long as it stays busy, so fixtures failed or overran their
        // deadlines with the machine's load, not with the code under test. Test processes
        // (and the service and peers they start) read one fixed, quiet measurement instead;
        // the gates are tested with explicit samples. A release build ignores this.
        if std::env::var_os("CORTEX_RESOURCE_MEASUREMENTS").is_none() {
            std::env::set_var("CORTEX_RESOURCE_MEASUREMENTS", "fixed-quiet");
        }
        REMOVE.store(
            Box::into_raw(Box::new(base)) as usize,
            std::sync::atomic::Ordering::SeqCst,
        );
        libc::atexit(remove_private_home);
    }
}
static REMOVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
extern "C" fn remove_private_home() {
    let pointer = REMOVE.swap(0, std::sync::atomic::Ordering::SeqCst) as *mut String;
    if !pointer.is_null() {
        let base = unsafe { Box::from_raw(pointer) };
        let _ = std::process::Command::new("/bin/rm")
            .args(["-rf", "--"])
            .arg(&*base)
            .status();
    }
}
#[used]
#[link_section = ".init_array"]
static PRIVATE_HOME: extern "C" fn() = private_home;
