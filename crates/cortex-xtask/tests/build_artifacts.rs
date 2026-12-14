//! A running Cargo test must not restart a different build's service.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn ok(out: Output) {
    assert!(
        out.status.success(),
        "status={}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir(root.join("tests")).unwrap();
    // The test-fast Cargo step names these packages explicitly. Only the service needs code.
    let others = [
        "workspace-protocol",
        "cortex-core",
        "cortex-engine",
        "cortex-owner-tools",
        "cortex-xtask",
    ];
    for package in others {
        fs::create_dir_all(root.join(package).join("src")).unwrap();
        fs::write(
            root.join(package).join("Cargo.toml"),
            format!("[package]\nname = {package:?}\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(package).join("src/lib.rs"), "").unwrap();
    }
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = {others:?}\nresolver = \"3\"\n[package]\nname = \"workspace-service\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nrestart-census = []\n"
        ),
    )
    .unwrap();
    fs::write(root.join("package-identity.json"), "{}").unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
fn main() {
    println!("{} {}", env!("CARGO_MANIFEST_DIR"), cfg!(feature = "restart-census"));
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("tests/launch.rs"),
        r#"
use std::{fs, path::Path, process::Command, thread, time::{Duration, Instant}};

#[test]
fn launch_and_restart() {
    let binary = std::path::PathBuf::from(std::env::var_os("CARGO_BIN_EXE_workspace-service").unwrap());
    let target = std::env::var_os("CARGO_TARGET_DIR").unwrap();
    assert_eq!(binary, Path::new(&target).join("debug/workspace-service"));
    let path_record = std::path::PathBuf::from(std::env::var_os("PATH_RECORD").unwrap());
    let expected = format!("{} {}\n", std::env::var("EXPECTED_CHECKOUT").unwrap(), cfg!(feature = "restart-census"));
    let launch = || {
        let child = Command::new(&binary).output().unwrap();
        assert!(child.status.success());
        assert_eq!(String::from_utf8(child.stdout).unwrap(), expected);
    };
    launch();
    let ready = path_record.with_extension("pending");
    fs::write(&ready, binary.as_os_str().as_encoded_bytes()).unwrap();
    fs::rename(ready, path_record).unwrap();
    if let Some(release) = std::env::var_os("RELEASE") {
        let until = Instant::now() + Duration::from_secs(30);
        while !Path::new(&release).exists() {
            assert!(Instant::now() < until, "competing Cargo build did not finish");
            thread::sleep(Duration::from_millis(10));
        }
    }
    launch();
}
"#,
    )
    .unwrap();
}

#[test]
fn concurrent_test_runs_keep_their_own_final_executable() {
    let rustup = PathBuf::from(std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".rustup")
            .into_os_string()
    }));
    let cargo_home = PathBuf::from(std::env::var_os("CARGO_HOME").unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".cargo")
            .into_os_string()
    }));
    let cargo = cargo_home.join("bin/cargo");
    let checkout = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("../..")
        .canonicalize()
        .unwrap();

    let scratch = Scratch(std::env::temp_dir().join(format!("xtask-final-{}", std::process::id())));
    fs::create_dir(&scratch.0).unwrap();
    let featured = scratch.0.join("featured-checkout");
    let plain = scratch.0.join("plain-checkout");
    let shared = scratch.0.join("shared");
    let configure = |cmd: &mut Command, root: &Path| {
        cmd.current_dir(root)
            .env("EXPECTED_CHECKOUT", root)
            .env("CARGO_HOME", &cargo_home)
            .env("RUSTUP_HOME", &rustup)
            .env("TMPDIR", &scratch.0)
            .env("CARGO_TARGET_DIR", &shared)
            .env("CARGO_BUILD_BUILD_DIR", &shared)
            .env("CORTEX_BUILD_MOUNT", "")
            .env_remove("CORTEX_REQUIRE_NAMESPACE_FIXTURES")
            .env_remove("CORTEX_REQUIRE_RESTART_JOURNEYS")
            .env_remove("RELEASE");
    };
    for root in [&featured, &plain] {
        fixture(root);
        fs::copy(
            checkout.join("rust-toolchain.toml"),
            root.join("rust-toolchain.toml"),
        )
        .unwrap();
        let mut lock = Command::new(&cargo);
        configure(&mut lock, root);
        ok(lock
            .args(["generate-lockfile", "--offline"])
            .output()
            .unwrap());
    }

    let run_a = |label: &str| {
        let mut cmd = Command::new(std::env::var_os("CARGO_BIN_EXE_cortex-xtask").unwrap());
        configure(&mut cmd, &featured);
        cmd.args(["test-fast", "--only", "cargo"])
            .env("PATH_RECORD", scratch.0.join(label));
        cmd
    };
    let release = scratch.0.join("release");
    let first = scratch.0.join("featured");
    let mut a = Running(
        run_a("featured")
            .env("RELEASE", &release)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let until = Instant::now() + Duration::from_secs(30);
    while !first.exists() {
        assert!(
            a.0.try_wait().unwrap().is_none(),
            "test-fast exited before first launch"
        );
        assert!(Instant::now() < until, "first test-fast launch timed out");
        thread::sleep(Duration::from_millis(10));
    }
    let a_path = PathBuf::from(fs::read_to_string(&first).unwrap());
    let gnu_timeout = ["timeout", "gnutimeout"]
        .into_iter()
        .find(|bin| {
            Command::new(bin)
                .arg("--version")
                .output()
                .is_ok_and(|out| {
                    out.status.success()
                        && String::from_utf8_lossy(&out.stdout).contains("GNU coreutils")
                })
        })
        .expect("GNU timeout");
    let mut b = Command::new(gnu_timeout);
    configure(&mut b, &plain);
    let b_result = b
        .args(["--kill-after=5", "20"])
        .arg(checkout.join("scripts/with-build-storage.sh"))
        .arg(&cargo)
        .args(["test", "--offline", "--locked", "--test", "launch"])
        .env("PATH_RECORD", scratch.0.join("plain"))
        .output()
        .unwrap();
    fs::write(release, "").unwrap();
    let a_status = a.0.wait().unwrap();
    eprint!("{}", String::from_utf8_lossy(&b_result.stderr));
    print!("{}", String::from_utf8_lossy(&b_result.stdout));
    ok(b_result);
    assert!(
        a_status.success(),
        "featured test-fast run failed after the competing build"
    );
    let b_path = PathBuf::from(fs::read_to_string(scratch.0.join("plain")).unwrap());
    assert_ne!(a_path, b_path);
    assert!(
        !a_path.exists(),
        "featured final output was not retired: {a_path:?}"
    );
    assert!(
        !b_path.exists(),
        "plain final output was not retired: {b_path:?}"
    );

    // Repeat with a warm compiler cache and no competing build. Cargo must bind
    // even a reused test harness to the new final target, then retire that target.
    let warm = run_a("single").output().unwrap();
    eprint!("{}", String::from_utf8_lossy(&warm.stderr));
    print!("{}", String::from_utf8_lossy(&warm.stdout));
    ok(warm);
    let single = PathBuf::from(fs::read_to_string(scratch.0.join("single")).unwrap());
    assert_ne!(a_path, single);
    assert!(!single.exists());
    assert!(shared.join("debug/deps").is_dir());
    assert!(!shared.join("debug/workspace-service").exists());
    println!(
        "featured {a_path:?}; plain {b_path:?}; warm single {single:?}; private targets retired"
    );
}

#[test]
fn mounted_cargo_cache_is_specific_to_the_linked_checkout() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("xtask-checkout-cache-{}", std::process::id())));
    fs::create_dir(&scratch.0).unwrap();
    let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let out = Command::new("bash")
        .arg("-ec")
        .arg(
            r#"
set -euo pipefail
umask 022
# Exercise the real storage selector and Cargo without using a host mount or
# a live repo's cache. Stub only mountpoint admission for this fixture path.
project=$1
case_root=$(pwd -P)
export CORTEX_BUILD_MOUNT="$case_root/mount"
mkdir "$CORTEX_BUILD_MOUNT" tools
printf '%s\n' '#!/bin/sh' 'test "$#" = 3 && test "$3" = "$CORTEX_BUILD_MOUNT"' > tools/mountpoint
chmod +x tools/mountpoint
export PATH="$case_root/tools:$PATH"
unset CARGO_TARGET_DIR CARGO_BUILD_BUILD_DIR
cargo="$CARGO_HOME/bin/cargo"
deadline=timeout
if [[ $(timeout --version 2>/dev/null) != *"GNU coreutils"* ]]; then deadline=gnutimeout; fi

git init -q seed
cd seed
printf '[workspace]\n[package]\nname = "checkout-freshness"\nversion = "0.1.0"\nedition = "2024"\n' > Cargo.toml
mkdir src
printf '#[test]\nfn old_regression() {}\n' > src/lib.rs
cp "$project/rust-toolchain.toml" .
"$cargo" generate-lockfile --offline
git add .
git -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm fixture
git worktree add -q --detach ../current HEAD
trap 'git worktree remove --force ../current' EXIT
printf '#[test]\nfn newly_added_regression() {}\n' >> ../current/src/lib.rs
# Cargo compares input mtimes to fingerprints; the other checkout may hold
# older source timestamps than the checkout that last populated the cache.
touch -t 200001010000 ../current/src/lib.rs

run_test() (
    cd "$1"
    root=$(pwd -P)
    . "$project/scripts/build-storage.sh"
    printf '%s\n' "$build_output" > "$case_root/packages-$2"
    printf '%s\n' "$CARGO_TARGET_DIR" > "$case_root/intermediates-$2"
    local_cache=$CARGO_TARGET_DIR
    export CARGO_BUILD_BUILD_DIR="$local_cache" CARGO_TARGET_DIR="$case_root/final-$2"
    "$deadline" --kill-after=5 30 "$cargo" test --locked --offline --lib -- --exact "$3" |
        tee "$case_root/output-$2"
    grep -Fx "test $3 ... ok" "$case_root/output-$2" > /dev/null
)

run_test "$case_root/seed" seed old_regression
run_test "$case_root/current" current newly_added_regression
cmp "$case_root/packages-seed" "$case_root/packages-current"
test "$(cat "$case_root/intermediates-seed")" != "$(cat "$case_root/intermediates-current")"
"#,
        )
        .arg("checkout-cache-fixture")
        .arg(checkout)
        .env(
            "CARGO_HOME",
            std::env::var_os("CARGO_HOME").unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap())
                    .join(".cargo")
                    .into_os_string()
            }),
        )
        .current_dir(&scratch.0)
        .output()
        .unwrap();
    println!("{}", String::from_utf8_lossy(&out.stdout));
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
    ok(out);
}
