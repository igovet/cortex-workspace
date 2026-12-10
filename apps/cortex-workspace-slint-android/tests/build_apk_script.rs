//! Runs the focused check of `package/build-apk.sh`: its success path and every failure path
//! (cargo output in another target directory, Kotlin compiler failure, signature-verifier failure,
//! missing library) that must not publish an APK. The check substitutes stub tools in a private
//! directory under the caller's private `TMPDIR`; no Android SDK or signing key is needed.

use std::path::PathBuf;
use std::process::Command;

#[test]
fn build_apk_script_fails_closed() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("package/check-build-apk.sh");
    let output = Command::new("sh")
        .arg(&script)
        .output()
        .expect("sh must start");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "check-build-apk.sh failed ({:?})\n{stdout}\n{stderr}",
        output.status
    );
    assert!(stdout.contains("all cases held"), "{stdout}");
}
