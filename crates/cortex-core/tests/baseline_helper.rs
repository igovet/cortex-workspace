//! The test-first baseline marker and the runtime's assertion helper (`scripts/expect-failure.sh`).
use cortex_core::{assignment_brief, lifecycle::plan};
use serde_json::{json, Value};
use std::process::{Command, Output};

fn helper(args: &[&str]) -> Output {
    let script = format!(
        "{}/../../scripts/expect-failure.sh",
        env!("CARGO_MANIFEST_DIR")
    );
    let scratch = format!("{}/target/baseline-helper", env!("CARGO_MANIFEST_DIR"));
    Command::new("/bin/sh")
        .arg(script)
        .args(args)
        .env("TMPDIR", scratch)
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn the_helper_succeeds_only_when_the_planned_baseline_failure_holds() {
    let failing = [
        "sh",
        "-c",
        "echo 'test parser::regression ... FAILED'; exit 101",
    ];
    let ok = helper(
        &[
            &["--exit", "101", "--match", "parser::regression", "--"],
            &failing[..],
        ]
        .concat(),
    );
    assert_eq!(ok.status.code(), Some(0), "{}", text(&ok));
    // The inner output is retained in the helper's own output.
    assert!(text(&ok).contains("parser::regression ... FAILED"));

    // Any nonzero status satisfies a baseline that names no exact status.
    let any = helper(&[&["--match", "FAILED", "--"], &failing[..]].concat());
    assert_eq!(any.status.code(), Some(0), "{}", text(&any));
}

#[test]
fn the_helper_rejects_a_passing_a_different_or_an_unnamed_failure() {
    // A prematurely passing regression is not a baseline.
    let passed = helper(&["--match", "x", "--", "sh", "-c", "echo x"]);
    assert_eq!(passed.status.code(), Some(1));
    assert!(
        text(&passed).contains("the command passed"),
        "{}",
        text(&passed)
    );
    // A different exit status.
    let status = helper(&[
        "--exit",
        "101",
        "--match",
        "boom",
        "--",
        "sh",
        "-c",
        "echo boom; exit 2",
    ]);
    assert_eq!(status.status.code(), Some(1));
    assert!(
        text(&status).contains("exited 2, expected 101"),
        "{}",
        text(&status)
    );
    // A different failure text.
    let other = helper(&[
        "--match",
        "expected message",
        "--",
        "sh",
        "-c",
        "echo other; exit 1",
    ]);
    assert_eq!(other.status.code(), Some(1));
    assert!(
        text(&other).contains("expected message"),
        "{}",
        text(&other)
    );
    // A missing assertion (no --match) and a missing command are usage errors.
    let unnamed = helper(&["--", "sh", "-c", "exit 1"]);
    assert_eq!(unnamed.status.code(), Some(2), "{}", text(&unnamed));
    let none = helper(&["--match", "x", "--"]);
    assert_eq!(none.status.code(), Some(2));
    let zero = helper(&["--exit", "0", "--match", "x", "--", "false"]);
    assert_eq!(zero.status.code(), Some(2));
}

/// The installed package ships `scripts/expect-failure.sh` alone: with no `TMPDIR` the helper
/// must fall back to a private `.tmp` below the current directory without sourcing a sibling.
#[test]
fn the_helper_runs_alone_without_tmpdir_and_keeps_scratch_in_the_project() {
    use std::os::unix::fs::PermissionsExt;
    let source = format!(
        "{}/../../scripts/expect-failure.sh",
        env!("CARGO_MANIFEST_DIR")
    );
    let dir = format!(
        "{}/target/baseline-helper-alone-{}",
        env!("CARGO_MANIFEST_DIR"),
        std::process::id()
    );
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = format!("{dir}/expect-failure.sh");
    std::fs::copy(&source, &script).unwrap();
    // Only the helper is in the directory: no project-tmp.sh next to it.
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    let out = Command::new("/bin/sh")
        .arg(&script)
        .args(["--match", "boom", "--", "sh", "-c", "echo boom; exit 1"])
        .current_dir(&dir)
        .env_remove("TMPDIR")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        text(&out).contains("baseline established"),
        "{}",
        text(&out)
    );
    let scratch = std::fs::metadata(format!("{dir}/.tmp")).expect("scratch folder in the project");
    assert!(scratch.is_dir());
    assert_eq!(scratch.permissions().mode() & 0o777, 0o700);
    // The helper leaves no scratch file behind.
    assert_eq!(std::fs::read_dir(format!("{dir}/.tmp")).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

fn plan_with(node_extra: Value) -> Value {
    let mut node = json!({"id":"baseline","role":"general","objective":"Add the regression.",
        "dependencies":[],"scope":["tests"],"competencies":["testing"]});
    for (key, value) in node_extra.as_object().unwrap() {
        node[key] = value.clone();
    }
    json!({"tasks":[node,
        {"id":"fix","role":"general","objective":"Fix the defect.","dependencies":["baseline"],
         "scope":["src"],"competencies":["backend"],"delivers":["fixed"]}],
        "outcomes":[{"id":"fixed","statement":"The defect is fixed."}],
        "verification":[["cargo","test","--locked"]]})
}

#[test]
fn the_baseline_marker_is_optional_boolean_and_additive() {
    // Absent: an ordinary plan is unchanged.
    assert!(plan::validate(&plan_with(json!({}))).is_ok());
    let marked = plan::validate(&plan_with(json!({"test_first_baseline":true}))).unwrap();
    assert_eq!(marked["tasks"][0]["test_first_baseline"], true);
    assert!(plan::validate(&plan_with(json!({"test_first_baseline":false}))).is_ok());
    assert!(plan::validate(&plan_with(json!({"test_first_baseline":null}))).is_ok());
    let refused = plan::validate(&plan_with(json!({"test_first_baseline":"yes"}))).unwrap_err();
    assert_eq!(refused.code(), "invalid_plan_node");
}

#[test]
fn the_baseline_guidance_names_the_helper_and_the_dependent_nodes() {
    let guidance = assignment_brief::baseline_guidance();
    let helper = guidance["helper"].as_str().unwrap();
    assert!(
        helper.ends_with(assignment_brief::BASELINE_HELPER),
        "{helper}"
    );
    assert!(guidance["usage"].as_str().unwrap().contains("--match"));
    let text = guidance["guidance"].as_str().unwrap();
    assert!(
        text.contains("not a passed check") && text.contains("dependent nodes"),
        "{text}"
    );
}
