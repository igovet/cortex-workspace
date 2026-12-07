//! Kill the actual service process at two durable outside-command boundaries.
use super::{call, Project, SessionRole};
use cortex_core::{OpenMode, ProjectKey, Store, StoreChannel};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::ExitStatusExt,
    },
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;
use workspace_service::{
    native_runtime::UnqualifiedRoutes, native_sessions::NativeHost, Config, LaunchSpec, Service,
};

const KEY: &str = "outside-crash-once";
const OUTPUT: &str = "retained crash fixture output\n";

fn project_key(root: &Path) -> ProjectKey {
    let channel = if workspace_protocol::channel::current().is_dev() {
        StoreChannel::Dev
    } else {
        StoreChannel::Release
    };
    ProjectKey::new(root, channel).unwrap()
}

pub(super) async fn child(mode: &str, base: &Path) {
    let root = base.join("project");
    let state = base.join("state");
    let service = Service::bind_native(
        Config {
            runtime_dir: base.join("run"),
            state_dir: state.clone(),
            allowed_root: base.to_owned(),
            launch: LaunchSpec::bare(),
            request_timeout: Duration::from_secs(8),
            shutdown_timeout: Duration::from_secs(2),
            event_capacity: 32,
        },
        std::sync::Arc::new(UnqualifiedRoutes),
    )
    .await
    .unwrap();
    if mode == "recover" {
        let project = std::fs::read_to_string(base.join("registration")).unwrap();
        service.activate(&project).await.unwrap();
        service.stop().await.unwrap();
        return;
    }

    let project = service
        .register(&root, "Outside crash fixture")
        .await
        .unwrap()["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    std::fs::write(base.join("registration"), &project).unwrap();
    let key = project_key(&root);
    let host = tokio::task::spawn_blocking(move || {
        NativeHost::open_workspace(key, Default::default(), state)
    })
    .await
    .unwrap()
    .unwrap();
    let store = Store::open(project_key(&root), OpenMode::RuntimeValidate).unwrap();
    let actor = format!("uid:{}", unsafe { libc::geteuid() });
    store
        .write(|db| {
            db.execute(
                "INSERT OR IGNORE INTO workspace_projects VALUES (?,?,?,'now',1)",
                (&project, root.to_str().unwrap(), &actor),
            )?;
            Ok(())
        })
        .unwrap();
    let draft = cortex_core::workspace::create_draft(&store, &project, &actor, &json!({
        "protocol":{"major":1,"minor":8},"requestId":"create-crash-test","projectId":project,
        "actorId":actor,"operation":"tasks.create","target":project,"expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Invoke one disposable outside command","checkout":{"kind":"main"}}
    })).unwrap().receipt;
    let started = cortex_core::workspace::start_native(&store, &project, &actor, &json!({
        "protocol":{"major":1,"minor":8},"requestId":"start-crash-test","projectId":project,
        "actorId":actor,"operation":"tasks.start","target":draft["target"],"expectedVersion":draft["entityVersion"],
        "ownerEpoch":null,"payload":{}
    })).unwrap();
    let task = started["task"].as_str().unwrap().to_owned();
    let owner = store
        .write(|db| {
            cortex_core::access::switch_tx(
                db,
                &task,
                "auto",
                "synthetic-crash-fixture",
                "acp_set_mode",
            )?;
            Ok(db.query_row(
                "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
                [&task],
                |r| {
                    Ok(cortex_core::ownership::OwnerEpoch {
                        owner: r.get(0)?,
                        epoch: r.get(1)?,
                    })
                },
            )?)
        })
        .unwrap();
    drop(store);
    let checkout = std::mem::ManuallyDrop::new(Project(root));
    let mut route = checkout.route();
    route.deadline = Duration::from_secs(30);
    let driver = host
        .dispatch(task, owner, SessionRole::Coordinator, route)
        .await
        .unwrap();
    let sentinel = base.join("effects/sentinel");
    let prompt = call(
        "outside_command",
        json!({
            "argv":["/bin/sh","-c","printf 'one\\n' >> \"$1\"; while [ ! -f \"$3\" ]; do /bin/sleep .02; done; printf '%s' \"$2\"; exit 7",
                "fixture",sentinel,OUTPUT,base.join("effects/finish")],
            "cwd":base.join("effects"),"request_key":KEY
        }),
    );
    let serving = tokio::spawn(service.serve());
    // Both branches leave the actual peer/relay prompt in flight until the
    // parent process terminates this service.
    let reply = driver.prompt(&prompt).await;
    panic!(
        "outside command returned before crash rendezvous: {reply:?}; service running={}",
        !serving.is_finished()
    );
}

fn receipt(store: &Store) -> (String, Value) {
    store.read(|db| {
        let mut query = db.prepare("SELECT task_id,result_json FROM runtime_requests WHERE operation='outside_command' AND request_key=?")?;
        let matches = query.query_map([KEY], |r| Ok((r.get::<_, String>(0)?,r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(matches.len(), 1);
        let (task, raw) = &matches[0];
        Ok((task.clone(), serde_json::from_str(raw)?))
    }).unwrap()
}

fn check_output(store: &Store, task: &str, result: &Value) {
    let id = result["large_output_id"].as_str().unwrap();
    let filename = store.read(|db| {
        let found: (String, String, i64, bool, i64) = db.query_row(
            "SELECT filename,source_ref,byte_count,truncated,exit_code FROM large_outputs WHERE id=? AND task_id=?",
            (id, task), |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
        )?;
        assert_eq!(found.1, format!("{:x}", Sha256::digest(OUTPUT.as_bytes())));
        assert_eq!((found.2,found.3,found.4), (OUTPUT.len() as i64,false,7));
        Ok(found.0)
    }).unwrap();
    assert_eq!(
        std::fs::read(
            store
                .key()
                .directory()
                .join(task)
                .join(".native-output")
                .join(filename)
        )
        .unwrap(),
        OUTPUT.as_bytes()
    );
    let reference = result["tool_call_ref"].as_str().unwrap();
    store
        .read(|db| {
            let count: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_FINISHED'
             AND json_extract(payload_json,'$.receipt.tool_call_ref')=?",
            (task,reference), |r| r.get(0),
        )?;
            assert_eq!(count, 1);
            Ok(())
        })
        .unwrap();
}

fn active_process(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|line| {
            line.rsplit_once(") ")
                .map(|(_, rest)| !rest.starts_with('Z'))
        })
        .unwrap_or(false)
}

// The fake engine and its relay are not the command supervisor. SIGKILL can
// leave them waiting for each other after the service's broker has gone away.
// Capture kernel process handles while they are still this service's children.
struct FakePeerProcesses(Vec<OwnedFd>);

impl FakePeerProcesses {
    fn capture(service: u32, executable: &Path) -> Self {
        fn children(pid: u32) -> Vec<u32> {
            let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
                return Vec::new();
            };
            threads
                .flatten()
                .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
                .flat_map(|ids| {
                    ids.split_whitespace()
                        .filter_map(|id| id.parse().ok())
                        .collect::<Vec<_>>()
                })
                .collect()
        }
        let same_executable = |pid| {
            std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|path| path == executable)
        };
        let first_arg = |pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .ok()
                .and_then(|bytes| bytes.split(|byte| *byte == 0).nth(1).map(<[u8]>::to_vec))
        };
        let relay_prefix = format!("/proc/{service}/fd/");
        let mut processes = Vec::new();
        for peer in children(service).into_iter().filter(|&pid| {
            same_executable(pid) && first_arg(pid).as_deref() == Some(b"native-host")
        }) {
            for pid in children(peer)
                .into_iter()
                .filter(|&pid| {
                    same_executable(pid)
                        && first_arg(pid)
                            .is_some_and(|arg| arg.starts_with(relay_prefix.as_bytes()))
                })
                .chain(std::iter::once(peer))
            {
                let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
                assert!(
                    fd >= 0,
                    "could not capture fake peer fixture: {}",
                    std::io::Error::last_os_error()
                );
                processes.push(unsafe { OwnedFd::from_raw_fd(fd as i32) });
            }
        }
        assert_eq!(
            processes.len(),
            2,
            "expected the fake ACP peer and its relay"
        );
        Self(processes)
    }

    fn terminate(&self) {
        for fd in &self.0 {
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
    }

    fn confirm_exited(&self) {
        for fd in &self.0 {
            let mut observed = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(
                unsafe { libc::poll(&mut observed, 1, 2000) },
                1,
                "fake peer did not exit"
            );
        }
    }
}

impl Drop for FakePeerProcesses {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub(super) async fn run() {
    for mode in ["pre", "post"] {
        // The build mount can give TMPDIR a path too long for a Unix socket.
        // The fixture owns and removes this exact mode-0700 directory.
        let base = Project::new_at(&crate::scratch::scratch_parent(), "outside-restart");
        let base = &base.0;
        std::fs::create_dir(base.join("project")).unwrap();
        std::fs::create_dir(base.join("effects")).unwrap();
        let marker = base.join("rendezvous");
        let sentinel = base.join("effects/sentinel");
        let executable = std::env::current_exe().unwrap();
        let mut child = Command::new(&executable)
            .args(["outside-restart-child", mode])
            .arg(base)
            .env("CORTEX_TEST_OUTSIDE_PHASE", mode)
            .env("CORTEX_TEST_OUTSIDE_SENTINEL", &sentinel)
            .env("CORTEX_TEST_OUTSIDE_RENDEZVOUS", &marker)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let child_pid = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if mode == "post"
                    && std::fs::read_to_string(&sentinel).is_ok_and(|value| value == "one\n")
                {
                    break 0;
                }
                if mode == "pre" {
                    if let Ok(value) = std::fs::read_to_string(&marker) {
                        if let Some(pid) = value
                            .trim()
                            .strip_prefix(&format!("{mode} "))
                            .and_then(|pid| pid.parse::<u32>().ok())
                        {
                            break pid;
                        }
                    }
                }
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "{mode}: service exited before rendezvous"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("service did not reach crash boundary");
        let peers = FakePeerProcesses::capture(child.id().unwrap(), &executable);
        let key = project_key(&base.join("project"));
        let store = Store::open(key.clone(), OpenMode::LiveReadOnly).unwrap();
        let (task, before) = receipt(&store);
        let reference = before["tool_call_ref"].as_str().unwrap();
        let output_dir = store.key().directory().join(&task).join(".native-output");
        if mode == "pre" {
            assert!(child_pid > 0 && active_process(child_pid));
            assert_ne!(before["settled"], true);
            assert!(!sentinel.exists(), "payload started before registration");
        } else {
            assert_ne!(before["complete"], true);
            assert_ne!(before["settled"], true);
            assert!(before["exit_code"].is_null());
            assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "one\n");
            let handle = &before["handle"];
            assert_eq!(handle["reference"], reference);
            assert!(handle["identity"]["pid"]
                .as_u64()
                .is_some_and(|pid| active_process(pid as u32)));
        }
        drop(store);
        child.start_kill().unwrap();
        assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGKILL));
        peers.terminate();
        peers.confirm_exited();
        if mode == "pre" {
            tokio::time::timeout(Duration::from_secs(5), async {
                while active_process(child_pid) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("gated child survived service death");
        } else {
            std::fs::write(base.join("effects/finish"), "exit now").unwrap();
            let handle = &before["handle"];
            let leaf = handle["status"].as_str().unwrap();
            assert_eq!(
                Path::new(leaf).file_name().and_then(|name| name.to_str()),
                Some(leaf)
            );
            let status = output_dir.join(leaf);
            let finished = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if let Ok(bytes) = std::fs::read(&status) {
                        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                            if value["state"] == "finished" {
                                break value;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("supervisor did not finish after real service death");
            assert_eq!(finished["ref"], reference);
            assert_eq!(finished["supervisor"], handle["identity"]);
            assert_eq!(finished["exit_code"], 7);
            assert_eq!(finished["byte_count"], OUTPUT.len());
            assert_eq!(
                finished["hash"],
                format!("{:x}", Sha256::digest(OUTPUT.as_bytes()))
            );
            let store = Store::open(key.clone(), OpenMode::LiveReadOnly).unwrap();
            assert_eq!(
                receipt(&store).1,
                before,
                "the dead service wrote a terminal receipt"
            );
        }

        let mut terminal = None;
        for _ in 0..2 {
            let mut restart = Command::new(&executable)
                .args(["outside-restart-child", "recover"])
                .arg(base)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let exit = tokio::time::timeout(Duration::from_secs(15), restart.wait())
                .await
                .unwrap()
                .unwrap();
            assert!(exit.success(), "{mode}: restart failed: {exit}");
            let store = Store::open(key.clone(), OpenMode::LiveReadOnly).unwrap();
            let (recovered_task, after) = receipt(&store);
            assert_eq!(recovered_task, task);
            assert_eq!(after["tool_call_ref"], reference);
            if mode == "pre" {
                assert_eq!(after["settled"], true);
                assert_eq!(after["complete"], false);
                assert_eq!(after["launched"], false);
                assert_eq!(after["outcome"], "not_started");
                assert!(after["exit_code"].is_null());
                assert!(!sentinel.exists(), "restart ran the gated effect");
            } else {
                assert_eq!(after["settled"], true);
                assert_eq!(after["complete"], true);
                assert_eq!(after["exit_code"], 7);
                if let Some(terminal) = &terminal {
                    assert_eq!(&after, terminal, "restart replaced the terminal receipt");
                }
                assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "one\n");
                check_output(&store, &task, &after);
                terminal = Some(after);
            }
        }
    }
}
