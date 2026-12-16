//! Run one argv (no shell) with a timeout, capturing bounded stdout/stderr tails.
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    /// `None` when killed by a signal (including timeout).
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub duration_ms: u128,
}

#[derive(Debug)]
pub enum RunError {
    Spawn(String),
}

struct Tail {
    buf: Vec<u8>,
    total: u64,
}

fn drain(mut r: impl Read + Send + 'static, cap: usize) -> std::thread::JoinHandle<Tail> {
    std::thread::spawn(move || {
        let mut t = Tail { buf: Vec::new(), total: 0 };
        let mut chunk = [0u8; 8192];
        while let Ok(n) = r.read(&mut chunk) {
            if n == 0 {
                break;
            }
            t.total += n as u64;
            t.buf.extend_from_slice(&chunk[..n]);
            if t.buf.len() > cap * 2 {
                let cut = t.buf.len() - cap;
                t.buf.drain(..cut);
            }
        }
        if t.buf.len() > cap {
            let cut = t.buf.len() - cap;
            t.buf.drain(..cut);
        }
        t
    })
}

/// Runs `argv` in `cwd`; the child gets its own process group so a timeout stops its descendants too.
pub fn run_argv(
    argv: &[String],
    cwd: &Path,
    timeout: Duration,
    env: &[(&str, &str)],
    tail_cap: usize,
) -> Result<RunOutput, RunError> {
    let (prog, args) = argv.split_first().ok_or_else(|| RunError::Spawn("empty argv".into()))?;
    let mut cmd = Command::new(prog);
    cmd.args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| RunError::Spawn(format!("{prog}: {e}")))?;
    let out = drain(child.stdout.take().expect("piped"), tail_cap);
    let err = drain(child.stderr.take().expect("piped"), tail_cap);
    let pgid = child.id() as i32;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => return Err(RunError::Spawn(e.to_string())),
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            // SAFETY: plain signal delivery to the child's own process group.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            break child.wait().map_err(|e| RunError::Spawn(e.to_string()))?;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Descendants that outlive the child would keep the pipes open; stop them too.
    // SAFETY: as above.
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    let (o, e) = (out.join().unwrap_or(Tail { buf: vec![], total: 0 }), err.join().unwrap_or(Tail { buf: vec![], total: 0 }));
    Ok(RunOutput {
        exit_code: status.code(),
        timed_out,
        stdout_tail: String::from_utf8_lossy(&o.buf).into_owned(),
        stderr_tail: String::from_utf8_lossy(&e.buf).into_owned(),
        stdout_bytes: o.total,
        stderr_bytes: e.total,
        duration_ms: started.elapsed().as_millis(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }
    fn run(script: &str, secs: u64) -> RunOutput {
        run_argv(&sh(script), Path::new("/"), Duration::from_secs(secs), &[], 1024).unwrap()
    }

    #[test]
    fn captures_output_and_exit_code() {
        let o = run("echo out; echo err >&2; exit 3", 5);
        assert_eq!((o.exit_code, o.timed_out), (Some(3), false));
        assert_eq!((o.stdout_tail.trim(), o.stderr_tail.trim()), ("out", "err"));
        assert_eq!((o.stdout_bytes, o.stderr_bytes), (4, 4));
    }
    #[test]
    fn keeps_only_the_tail_but_counts_everything() {
        let o = run("i=0; while [ $i -lt 5000 ]; do echo line$i; i=$((i+1)); done", 10);
        assert!(o.stdout_bytes > 30_000);
        assert!(o.stdout_tail.len() <= 1024);
        assert!(o.stdout_tail.trim_end().ends_with("line4999"));
    }
    #[test]
    fn timeout_kills_the_process_group() {
        let t = Instant::now();
        let o = run("sleep 30 & sleep 30", 1);
        assert!(o.timed_out && o.exit_code.is_none());
        assert!(t.elapsed() < Duration::from_secs(10));
    }
    #[test]
    fn spawn_failure_and_env_and_cwd() {
        assert!(run_argv(&["/definitely/missing".into()], Path::new("/"), Duration::from_secs(1), &[], 10).is_err());
        let o = run_argv(&sh("echo $FOO; pwd"), Path::new("/tmp"), Duration::from_secs(5), &[("FOO", "bar")], 100).unwrap();
        assert_eq!(o.stdout_tail, "bar\n/tmp\n");
    }
}
