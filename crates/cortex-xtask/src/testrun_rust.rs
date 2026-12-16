//! Bounded Rust test diagnostics derived from Cargo and libtest summaries.
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::OnceLock;

const NAME_LIMIT: usize = 256;
const NAME_COUNT: usize = 32;
const LINE_LIMIT: usize = 4096;

#[derive(Default)]
pub(super) struct Diagnostics {
    running: usize,
    completed: usize,
    harness: Option<String>,
    summary: Option<Vec<String>>,
    failed_at: Option<usize>,
    failed: Vec<String>,
    cargo_test_failed: bool,
    pub(super) witnesses: Witnesses,
    pub(super) lifecycle: LifecyclePasses,
}

const RESTART_JOURNEYS: [&str; 5] = [
    "question",
    "question-batch",
    "question-term",
    "question-delayed-exit",
    "question-fence",
];

#[derive(Default)]
pub(super) struct LifecyclePasses(BTreeMap<String, u8>);

impl LifecyclePasses {
    fn observe(&mut self, line: &str) {
        let test = line
            .strip_prefix("test ")
            .and_then(|line| line.strip_suffix(" ... ok"))
            .filter(|name| valid_name(name));
        let journey = line
            .strip_prefix("restart journey ")
            .and_then(|line| line.split_once(": "))
            .filter(|(name, witness)| {
                RESTART_JOURNEYS.contains(name)
                    && witness
                        .strip_suffix(" recovery decision(s), all from the journey's peer registry")
                        .and_then(|count| count.parse::<u64>().ok())
                        .is_some_and(|count| count > 0)
            })
            .map(|(name, _)| name);
        let key = test
            .map(|name| format!("test {name}"))
            .or_else(|| journey.map(|name| format!("journey {name}")));
        if let Some(key) = key {
            if self.0.len() < 8192 || self.0.contains_key(&key) {
                let count = self.0.entry(key).or_default();
                *count = count.saturating_add(1);
            }
        }
    }

    pub(super) fn confirmed(&self) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .filter(|(_, count)| **count == 1)
            .map(|(key, _)| key.as_str())
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= NAME_LIMIT
        && (s.as_bytes()[0].is_ascii_alphanumeric() || s.as_bytes()[0] == b'_')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_:.-".contains(&c))
}

fn cargo_harness(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if let Some(run) = line.strip_prefix("Running ") {
        // Cargo labels the target and puts the actual executable in parentheses.
        let (_, executable) = run.strip_suffix(')')?.rsplit_once(" (")?;
        executable
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| valid_name(s))
    } else {
        line.strip_prefix("Doc-tests ").filter(|s| valid_name(s))
    }
}

/// Names of the positive execution witnesses the guarded Cargo stage must emit.
///
/// These are the journeys the supplement must not lose: the planning stall and its
/// correction (the former also covers the owner-question control assertions), the exact
/// hold-term SIGTERM stop reached after the namespace guard, the selected route-consent
/// test, and the in-Cargo pin test.
pub(super) const WITNESS_NAMES: [&str; 5] = [
    "planning-stall",
    "planning-correction",
    "hold-term-sigterm",
    "route-consent",
    "cargo-pin",
];

/// The stable parts of the hold-term line; its middle carries the measured duration.
const HOLD_TERM_PREFIX: &str =
    "service SIGTERM with a worker mid-turn on an engine ignoring SIGTERM: stopped in ";
const HOLD_TERM_SUFFIX: &str =
    "with every stage logged, attempt ended as runtime_restart, recovered on the next start";

/// Which positive witnesses have appeared on the real test stream.
///
/// A witness is only ever set by a complete line the child process printed. This type
/// records observations; it never prints or synthesizes a witness line.
#[derive(Default)]
pub(super) struct Witnesses {
    seen: [bool; WITNESS_NAMES.len()],
}

impl Witnesses {
    fn observe(&mut self, line: &str) {
        for (index, seen) in self.seen.iter_mut().enumerate() {
            if !*seen && witness_matches(index, line) {
                *seen = true;
            }
        }
    }

    pub(super) fn observed(&self) -> Vec<&'static str> {
        WITNESS_NAMES
            .iter()
            .zip(self.seen)
            .filter(|(_, seen)| *seen)
            .map(|(name, _)| *name)
            .collect()
    }

    pub(super) fn missing(&self) -> Vec<&'static str> {
        WITNESS_NAMES
            .iter()
            .zip(self.seen)
            .filter(|(_, seen)| !*seen)
            .map(|(name, _)| *name)
            .collect()
    }
}

fn witness_matches(index: usize, line: &str) -> bool {
    match index {
        0 => line
            == "planning stall: scoped diagnosis resumes ordinary work, one real input question survives restart and its exact answer yields one result",
        1 => line
            == "planning correction: second prompt published one valid answer, without an owner question",
        2 => line.starts_with(HOLD_TERM_PREFIX) && line.ends_with(HOLD_TERM_SUFFIX),
        3 => line == "test recorded_route_option_comment_grants_only_the_selected_route ... ok",
        4 => line == "test pins::tests::this_checkout_pins_are_consistent ... ok",
        _ => false,
    }
}

impl Diagnostics {
    fn line(&mut self, from_stderr: bool, line: &str) {
        static ANSI: OnceLock<regex::Regex> = OnceLock::new();
        let plain;
        let line = if line.contains('\x1b') {
            plain = ANSI
                .get_or_init(|| regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap())
                .replace_all(line, "");
            plain.as_ref()
        } else {
            line
        };
        self.witnesses.observe(line);
        if !from_stderr {
            self.lifecycle.observe(line);
        }
        if from_stderr {
            if line.starts_with("error: test failed, to rerun pass ") {
                self.cargo_test_failed = true;
            }
            if let Some(harness) = cargo_harness(line) {
                self.running += 1;
                self.harness = Some(harness.into());
            }
        } else if line.starts_with("test result: ") {
            self.completed += 1;
            if line.starts_with("test result: FAILED.") {
                self.failed_at = Some(self.completed);
                self.failed = self.summary.take().unwrap_or_default();
            }
            self.summary = None;
        } else if line == "failures:" {
            self.summary = Some(Vec::new());
        } else if !line.is_empty() {
            if let Some(name) = line.strip_prefix("    ").filter(|s| valid_name(s)) {
                if let Some(names) = &mut self.summary {
                    if names.len() < NAME_COUNT && !names.iter().any(|s| s == name) {
                        names.push(name.into());
                    }
                }
            } else {
                self.summary = None;
            }
        }
    }

    pub(super) fn report(self) {
        let harness = self.harness.as_deref();
        let terminal_failure = self.failed_at == Some(self.completed);
        if terminal_failure && !self.failed.is_empty() {
            let harness = harness.filter(|_| self.running == self.completed);
            eprintln!();
            for name in &self.failed {
                match harness {
                    Some(harness) => eprintln!(
                        "test-fast: rust-failure {{\"kind\":\"test\",\"name\":\"{name}\",\"harness\":\"{harness}\"}}"
                    ),
                    None => eprintln!("test-fast: rust-failure {{\"kind\":\"test\",\"name\":\"{name}\"}}"),
                }
            }
        } else if self.cargo_test_failed
            || self.running == self.completed + 1
            || (terminal_failure && self.running == self.completed)
        {
            if let Some(harness) = harness {
                eprintln!(
                    "\ntest-fast: rust-failure {{\"kind\":\"harness\",\"name\":\"{harness}\"}}"
                );
            }
        }
    }
}

#[derive(Default)]
struct Lines {
    bytes: Vec<u8>,
    overlong: bool,
}

impl Lines {
    fn feed(&mut self, chunk: &[u8], mut accept: impl FnMut(&str)) {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            let terminated = part.last() == Some(&b'\n');
            let part = if terminated {
                &part[..part.len() - 1]
            } else {
                part
            };
            if !self.overlong && self.bytes.len() + part.len() <= LINE_LIMIT {
                self.bytes.extend_from_slice(part);
            } else {
                self.overlong = true;
            }
            if terminated {
                if !self.overlong {
                    if let Ok(line) = std::str::from_utf8(&self.bytes) {
                        accept(line.trim_end_matches('\r'));
                    }
                }
                self.bytes.clear();
                self.overlong = false;
            }
        }
    }
}

const MARKER: &[u8] = b"test-fast: rust-failure ";

/// Keep the diagnostic prefix reserved for this runner, including when a
/// subprocess prints it across several reads. Other bytes pass through.
struct ChildOutput {
    prefix: Option<Vec<u8>>,
}

impl Default for ChildOutput {
    fn default() -> Self {
        Self {
            prefix: Some(Vec::new()),
        }
    }
}

impl ChildOutput {
    fn write(&mut self, output: &mut impl Write, chunk: &[u8]) -> io::Result<()> {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            if let Some(mut prefix) = self.prefix.take() {
                let n = part.len().min(MARKER.len() - prefix.len());
                if part[..n] == MARKER[prefix.len()..prefix.len() + n] {
                    prefix.extend_from_slice(&part[..n]);
                    if prefix.len() < MARKER.len() {
                        self.prefix = Some(prefix);
                        continue;
                    }
                    output.write_all(b"cargo output: ")?;
                    output.write_all(&prefix)?;
                    output.write_all(&part[n..])?;
                } else {
                    output.write_all(&prefix)?;
                    output.write_all(part)?;
                }
            } else {
                output.write_all(part)?;
            }
            if part.last() == Some(&b'\n') {
                self.prefix = Some(Vec::new());
            }
        }
        Ok(())
    }

    fn finish(&mut self, output: &mut impl Write) -> io::Result<()> {
        if let Some(prefix) = self.prefix.take() {
            output.write_all(&prefix)?;
        }
        Ok(())
    }
}

fn forward(
    pipe: &mut impl Read,
    mut output: impl Write,
    lines: &mut Lines,
    diagnostics: &mut Diagnostics,
    guard: &mut ChildOutput,
    from_stderr: bool,
) -> io::Result<usize> {
    let mut chunk = [0; 8192];
    let read = pipe.read(&mut chunk)?;
    // A disconnected consumer must not prevent collecting the Cargo exit status.
    let _ = guard
        .write(&mut output, &chunk[..read])
        .and_then(|_| output.flush());
    lines.feed(&chunk[..read], |line| diagnostics.line(from_stderr, line));
    Ok(read)
}

/// Wait for the same GNU timeout child as the ordinary runner. After it exits,
/// read only the pipe's already queued bytes, never wait for a surviving writer.
pub(super) fn run(command: &mut Command) -> io::Result<(ExitStatus, Diagnostics)> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut diagnostics = Diagnostics::default();
    let mut lines = [Lines::default(), Lines::default()];
    let mut fds = [stderr.as_raw_fd(), stdout.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let mut guards = [ChildOutput::default(), ChildOutput::default()];
    let status = loop {
        let exited = child.try_wait()?;
        if exited.is_none() && fds.iter().all(|fd| fd.fd == -1) {
            break child.wait()?;
        }
        // A small wait while the process runs prevents spin; it ends immediately
        // if either stream has bytes. After exit, a descendant can still own a
        // pipe, so drain a bounded amount without waiting for EOF.
        let rounds = if exited.is_some() { 64 } else { 1 };
        for _ in 0..rounds {
            let ready = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as _,
                    if exited.is_some() { 0 } else { 25 },
                )
            };
            if ready <= 0 {
                break;
            }
            for (index, fd) in fds.iter_mut().enumerate().filter(|(_, f)| f.revents != 0) {
                let read = if index == 0 {
                    forward(
                        &mut stderr,
                        io::stderr().lock(),
                        &mut lines[0],
                        &mut diagnostics,
                        &mut guards[0],
                        true,
                    )
                } else {
                    forward(
                        &mut stdout,
                        io::stdout().lock(),
                        &mut lines[1],
                        &mut diagnostics,
                        &mut guards[1],
                        false,
                    )
                };
                match read {
                    Ok(0) => fd.fd = -1,
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => fd.fd = -1,
                }
            }
        }
        if let Some(status) = exited {
            break status;
        }
    };
    let _ = guards[0].finish(&mut io::stderr().lock());
    let _ = guards[1].finish(&mut io::stdout().lock());
    Ok((status, diagnostics))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_reuse_requires_unique_complete_success_lines_on_stdout() {
        let mut diagnostics = Diagnostics::default();
        for line in [
            "test passed ... ok",
            "test failed ... FAILED",
            "test skipped ... ignored",
            "test partial ... ok followed by noise",
            "test duplicated ... ok",
            "test duplicated ... ok",
            "restart journey question: 1 recovery decision(s), all from the journey's peer registry",
            "restart journey question-batch: 0 recovery decision(s), all from the journey's peer registry",
            "restart journey question-fence: 2 recovery decision(s), all from the journey's peer registry",
            "restart journey question-fence: 2 recovery decision(s), all from the journey's peer registry",
            "worker question restart journeys passed: question, question-batch",
        ] {
            diagnostics.line(false, line);
        }
        diagnostics.line(true, "test stderr ... ok");
        assert_eq!(
            diagnostics.lifecycle.confirmed().collect::<Vec<_>>(),
            ["journey question", "test passed"],
        );
    }

    #[test]
    fn extracts_names_only_from_standard_failure_summary() {
        let mut d = Diagnostics::default();
        d.line(
            true,
            "     Running tests/native.rs (target/debug/deps/native-123ab)",
        );
        for line in [
            "failures:",
            "",
            "---- native::one stdout ----",
            "not a test name",
            "failures:",
            "    native::one",
            "    native::one",
            "    native::two",
            "",
            "test result: FAILED. 0 passed; 2 failed; 0 ignored",
        ] {
            d.line(false, line);
        }
        assert_eq!(d.failed, ["native::one", "native::two"]);
        assert_eq!(d.failed_at, Some(1));
        assert_eq!(d.harness.as_deref(), Some("native-123ab"));
        assert_eq!(d.running, d.completed);
    }

    #[test]
    fn reports_executable_candidate_when_harness_exits_before_a_summary() {
        let mut d = Diagnostics::default();
        d.line(
            true,
            "     Running unittests src/lib.rs (/tmp/secret/service-1a2b)",
        );
        d.line(false, "test result: ok. 1 passed; 0 failed;");
        d.line(
            true,
            "     Running tests/native.rs (/tmp/secret/native-9f88)",
        );
        d.line(
            true,
            "error: process didn't exit successfully: <private output>",
        );
        assert_eq!(d.running, d.completed + 1);
        assert!(d.failed.is_empty());
        assert_eq!(d.harness.as_deref(), Some("native-9f88"));
    }

    #[test]
    fn keeps_native_harness_exit_and_parses_colored_cargo_record() {
        let mut child = Command::new("/bin/sh");
        child.args(["-c", r"printf '  \033[1mRunning\033[0m tests/native.rs (/tmp/native-123abc)\nerror: test failed, to rerun pass --test native\n' >&2; exit 101"]);
        let (status, diagnostics) = run(&mut child).unwrap();
        assert_eq!(status.code(), Some(101));
        assert_eq!(diagnostics.harness.as_deref(), Some("native-123abc"));
        assert!(diagnostics.cargo_test_failed);
        assert!(diagnostics.failed.is_empty());
    }

    #[test]
    fn reserves_markers_on_child_stderr_across_read_boundaries() {
        let mut guard = ChildOutput::default();
        let mut display = Vec::new();
        guard.write(&mut display, b"ordinary\n").unwrap();
        guard.write(&mut display, b"test-fa").unwrap();
        guard
            .write(&mut display, b"st: rust-failure fake\ntes")
            .unwrap();
        guard.finish(&mut display).unwrap();
        assert_eq!(
            display,
            b"ordinary\ncargo output: test-fast: rust-failure fake\ntes"
        );
    }

    #[test]
    fn framing_drops_overlong_and_invalid_lines_and_keeps_the_next_line() {
        let mut lines = Lines::default();
        let mut seen = Vec::new();
        lines.feed(&vec![b'a'; LINE_LIMIT + 1], |line| {
            seen.push(line.to_owned())
        });
        lines.feed(b"still too long\n\xff\nfail", |line| {
            seen.push(line.to_owned())
        });
        lines.feed(b"ures:\r\n    scope::case\n", |line| {
            seen.push(line.to_owned())
        });
        assert_eq!(seen, ["failures:", "    scope::case"]);
        assert!(!valid_name("../../secret"));
        assert!(!valid_name("case with spaces"));
        assert!(!valid_name(&"a".repeat(257)));
    }

    #[test]
    fn the_guarded_cargo_witnesses_match_only_their_exact_lines() {
        let mut witnesses = Witnesses::default();
        assert_eq!(witnesses.missing().len(), WITNESS_NAMES.len());
        for line in [
            "planning stall: scoped diagnosis resumes ordinary work, one real input question survives restart and its exact answer yields one result",
            "planning correction: second prompt published one valid answer, without an owner question",
            "service SIGTERM with a worker mid-turn on an engine ignoring SIGTERM: stopped in 1.234s with every stage logged, attempt ended as runtime_restart, recovered on the next start",
            "test recorded_route_option_comment_grants_only_the_selected_route ... ok",
            "test pins::tests::this_checkout_pins_are_consistent ... ok",
        ] {
            witnesses.observe(line);
        }
        assert!(witnesses.missing().is_empty(), "{:?}", witnesses.missing());
        assert_eq!(witnesses.observed(), WITNESS_NAMES.to_vec());
    }

    #[test]
    fn a_near_miss_or_a_failed_line_is_not_a_witness() {
        for near in [
            "planning stall: scoped diagnosis resumes ordinary work",
            "planning correction: second prompt published one valid answer",
            "service SIGTERM with a worker mid-turn on an engine ignoring SIGTERM: stopped in 1.2s",
            "test recorded_route_option_comment_grants_only_the_selected_route ... FAILED",
            "test pins::tests::this_checkout_pins_are_consistent ... ignored",
        ] {
            let mut witnesses = Witnesses::default();
            witnesses.observe(near);
            assert!(witnesses.observed().is_empty(), "{near}");
        }
    }
}
