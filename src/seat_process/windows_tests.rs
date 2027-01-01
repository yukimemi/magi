use super::Running;
use crate::{retention::OutputLease, writer_intent::WriterScope};
use std::{
    fs,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(10);
const ROOT: &str = "MAGI_TEST_WINDOWS_WRITER_ROOT";
const ROLE: &str = "MAGI_TEST_WINDOWS_WRITER_ROLE";

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
    fn WaitForSingleObject(object: RawHandle, millis: u32) -> u32;
}

pub(crate) fn helper(root: &Path, role: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "seat_process::windows_tests::writer_helper"])
        .env(ROOT, root)
        .env(ROLE, role);
    cmd
}

// Hold the actual process handle across cleanup, not a PID that might be reused.
pub(crate) fn live_tool(root: &Path) -> OwnedHandle {
    let deadline = Instant::now() + LIMIT;
    let path = root.join("tool.pid");
    while !path.exists() {
        assert!(Instant::now() < deadline, "grandchild did not report ready");
        std::thread::sleep(Duration::from_millis(5));
    }
    let pid = fs::read_to_string(path).unwrap().parse().unwrap();
    // SAFETY: request SYNCHRONIZE only; the successful call transfers a handle.
    let raw = unsafe { OpenProcess(0x0010_0000, 0, pid) };
    assert!(!raw.is_null(), "{}", std::io::Error::last_os_error());
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    assert_eq!(wait_status(&handle, 0), 258, "tool already exited");
    handle
}

pub(crate) fn wait_status(handle: &OwnedHandle, millis: u32) -> u32 {
    // SAFETY: the borrowed process handle remains valid throughout the wait.
    unsafe { WaitForSingleObject(handle.as_raw_handle(), millis) }
}

fn intent(root: &Path) -> (PathBuf, serde_json::Value) {
    let mut records = fs::read_dir(root.join("writer-intents"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|s| s == "json"));
    let path = records
        .next()
        .expect("writer intent must precede execution");
    assert!(
        records.next().is_none(),
        "expected one intent per invocation"
    );
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(
        Path::new(json["worktree"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        root.join("worktree").canonicalize().unwrap()
    );
    (path, json["state"].clone())
}

fn launch(root: &Path, role: &str) -> Running {
    let worktree = root.join("worktree");
    fs::create_dir(&worktree).unwrap();
    let mut command = helper(root, role);
    command.stdout(std::process::Stdio::piped());
    Running::spawn(
        command.into(),
        None,
        vec![OutputLease::pre_clean(root).unwrap()],
        Some(WriterScope {
            run_dir: root,
            worktree: &worktree,
        }),
    )
    .unwrap()
}

#[test]
fn writer_helper() {
    let Some(root) = std::env::var_os(ROOT) else {
        return;
    };
    let root = PathBuf::from(root);
    match std::env::var(ROLE).unwrap().as_str() {
        "owner" => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _entered = runtime.enter();
            let _running = launch(&root, "orphan");
            std::thread::sleep(LIMIT * 3);
        }
        role @ ("pre-assignment-async" | "pre-assignment-sync") => {
            crate::win_job::BEFORE_ASSIGN.with(|hook| {
                hook.set(Some(|pid| {
                    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
                    fs::write(root.join("pid.tmp"), pid.to_string()).unwrap();
                    fs::rename(root.join("pid.tmp"), root.join("tool.pid")).unwrap();
                    // The parent kills this owner while it is at the launch gate.
                    std::thread::park_timeout(LIMIT * 3);
                    panic!("owner was not stopped at the launch gate");
                }));
            });
            if role == "pre-assignment-async" {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let _entered = runtime.enter();
                let _running = launch(&root, "denied");
            } else {
                let worktree = root.join("worktree");
                fs::create_dir(&worktree).unwrap();
                let scope = WriterScope {
                    run_dir: &root,
                    worktree: &worktree,
                };
                let _running = crate::win_job::WriterJob::spawn_sync(
                    &mut helper(&root, "denied"),
                    Some(scope),
                )
                .unwrap();
            }
            panic!("launch gate was not exercised");
        }
        "nested-owner" => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let inner = root.join("inner");
                fs::create_dir(&inner).unwrap();
                let mut running = launch(&inner, "orphan");
                let stop = tokio::time::timeout(LIMIT, async {
                    while !root.join("stop-inner").exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });
                stop.await.unwrap();
                running.finish().await;
                fs::create_dir(root.join("inner-finished")).unwrap();
                tokio::time::sleep(LIMIT * 3).await;
            });
        }
        "orphan" => {
            assert_eq!(intent(&root).1, "pending");
            let err = helper(&root, "denied")
                .creation_flags(0x0100_0000) // CREATE_BREAKAWAY_FROM_JOB
                .spawn()
                .expect_err("ordinary breakaway was allowed");
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            drop(helper(&root, "tool").spawn().unwrap());
        }
        "pipe-owner" => {
            assert_eq!(intent(&root).1, "pending");
            drop(helper(&root, "tool").spawn().unwrap());
            let _tool = live_tool(&root);
            println!("leader-exited-with-inherited-pipes");
        }
        "tool" => {
            fs::write(root.join("pid.tmp"), std::process::id().to_string()).unwrap();
            fs::rename(root.join("pid.tmp"), root.join("tool.pid")).unwrap();
            std::thread::sleep(LIMIT * 3); // Bound stray processes even if containment regresses.
            fs::write(root.join("tool-exited-naturally"), b"missed cleanup").unwrap();
        }
        "cache-client" => {
            // Model the daemon connection made by clients that ignore
            // SCCACHE_CLIENT_SIDE. A configured local daemon must not receive it.
            let port = std::env::var("SCCACHE_SERVER_PORT")
                .unwrap()
                .parse::<u16>()
                .unwrap();
            if std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() {
                fs::write(root.join("delegated"), b"outside the Job").unwrap();
            }
        }
        "storage-client" => {
            use std::io::{Read as _, Write as _};
            let port = std::env::var("SCCACHE_SERVER_PORT")
                .unwrap()
                .parse::<u16>()
                .unwrap();
            let mut client =
                std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
            client.set_read_timeout(Some(LIMIT)).unwrap();
            // StorageGetRaw, followed by a forbidden daemon-side Compile on
            // the same connection. The body stands in for the opaque key.
            client
                .write_all(&[0, 0, 0, 7, 7, 0, 0, 0, 1, 2, 3])
                .unwrap();
            let mut reply = [0; 11];
            client.read_exact(&mut reply).unwrap();
            assert_eq!(reply, [0, 0, 0, 7, 8, 0, 0, 0, 3, 2, 1]);
            client.write_all(&[0, 0, 0, 4, 4, 0, 0, 0]).unwrap();
            assert_eq!(
                client.read(&mut reply).unwrap_or_else(|error| {
                    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
                    0
                }),
                0
            );
        }
        "compiler-wrappers" => {
            for (name, marker) in [
                ("RUSTC_WRAPPER", "compiler-wrapped"),
                ("RUSTC_WORKSPACE_WRAPPER", "workspace-wrapped"),
            ] {
                let executable = std::env::var_os(name).unwrap();
                assert!(
                    Command::new(executable)
                        .arg(root.join(marker))
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
        "denied" => fs::write(root.join("ran"), b"unexpected execution").unwrap(),
        other => panic!("unknown helper role {other}"),
    }
}

#[tokio::test]
async fn finish_after_leader_exit_stops_only_its_own_grandchild() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let mut first = launch(a.path(), "orphan");
    let mut second = launch(b.path(), "orphan");
    let first_tool = live_tool(a.path());
    let second_tool = live_tool(b.path());
    assert!(first.child().wait().await.unwrap().success());
    let (path, state) = intent(a.path());
    assert_eq!(state, "pending");
    assert!(OutputLease::pre_clean(a.path()).is_err());
    tokio::time::timeout(LIMIT, first.finish()).await.unwrap();
    assert_eq!(wait_status(&first_tool, 0), 0);
    assert!(OutputLease::pre_clean(a.path()).is_ok());
    assert_eq!(intent(a.path()), (path, "complete".into()));
    assert_eq!(wait_status(&second_tool, 0), 258);
    assert_eq!(intent(b.path()).1, "pending");
    assert!(OutputLease::pre_clean(b.path()).is_err());
    tokio::time::timeout(LIMIT, second.finish()).await.unwrap();
    assert_eq!(wait_status(&second_tool, 0), 0);
}

#[tokio::test]
async fn timeout_drops_waiter_but_unlocks_only_after_tree_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut running = launch(root, "orphan");
    let tool = live_tool(root);
    assert!(running.child().wait().await.unwrap().success());
    let (path, state) = intent(root);
    assert_eq!(state, "pending");
    assert!(OutputLease::pre_clean(root).is_err());
    // The leader is already dead but its tool is not. Expiring the
    // operation future must still transfer both Job and lease to cleanup.
    assert!(
        tokio::time::timeout(Duration::ZERO, async move {
            use tokio::io::AsyncReadExt;
            let mut pipe = running.child().stdout.take().unwrap();
            let mut transcript = Vec::new();
            pipe.read_to_end(&mut transcript).await.unwrap();
            running.finish().await;
        })
        .await
        .is_err()
    );
    let deadline = Instant::now() + LIMIT;
    let _next_owner = loop {
        if let Ok(lease) = OutputLease::pre_clean(root) {
            break lease;
        }
        assert!(
            Instant::now() < deadline,
            "cancelled writer did not release lease"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    };
    assert_eq!(wait_status(&tool, 0), 0, "writer survived lease handoff");
    assert_eq!(intent(root), (path, "complete".into()));
}

#[tokio::test]
async fn nested_job_can_finish_without_killing_its_outer_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let inner = root.join("inner");
    let mut outer = launch(root, "nested-owner");
    let tool = live_tool(&inner);
    assert_eq!(intent(&inner).1, "pending");
    assert!(OutputLease::pre_clean(&inner).is_err());

    fs::create_dir(root.join("stop-inner")).unwrap();
    tokio::time::timeout(LIMIT, async {
        while !root.join("inner-finished").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("inner Job did not finish");

    assert_eq!(wait_status(&tool, 0), 0);
    assert_eq!(intent(&inner).1, "complete");
    assert!(OutputLease::pre_clean(&inner).is_ok());
    assert!(
        outer.child().try_wait().unwrap().is_none(),
        "inner cleanup killed the outer writer"
    );
    assert_eq!(intent(root).1, "pending");
    assert!(OutputLease::pre_clean(root).is_err());
    tokio::time::timeout(LIMIT, outer.finish()).await.unwrap();
    assert_eq!(intent(root).1, "complete");
}

#[tokio::test]
async fn direct_launchers_stop_inherited_pipe_writers_before_eof() {
    for synchronous in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        fs::create_dir(&worktree).unwrap();
        let scope = Some(WriterScope {
            run_dir: root.path(),
            worktree: &worktree,
        });
        let mut command = helper(root.path(), "pipe-owner");
        command.arg("--nocapture");
        let output = if synchronous {
            crate::writer_process::output(&mut command, scope).unwrap()
        } else {
            crate::writer_process::async_output(&mut command.into(), scope)
                .await
                .unwrap()
        };
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("leader-exited-with-inherited-pipes")
        );
        assert!(!root.path().join("tool-exited-naturally").exists());
        assert_eq!(intent(root.path()).1, "complete");
    }
}

#[test]
fn managed_cache_client_cannot_contact_the_configured_external_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut command = helper(tmp.path(), "cache-client");
    command
        .env_remove("SCCACHE_CLIENT_SIDE")
        .env(
            "SCCACHE_SERVER_PORT",
            daemon.local_addr().unwrap().port().to_string(),
        )
        .env("SCCACHE_LOG", "debug");
    let status = crate::writer_process::status(&mut command, None).unwrap();
    assert!(status.success());
    assert!(!tmp.path().join("delegated").exists());
}

#[tokio::test]
async fn managed_cache_preserves_storage_but_refuses_server_side_compiles() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let tmp = tempfile::tempdir().unwrap();
    let backend = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let mut command: tokio::process::Command = helper(tmp.path(), "storage-client").into();
    command
        .env("SCCACHE_CLIENT_SIDE", "1")
        .env("SCCACHE_LOG", "debug")
        .env(
            "SCCACHE_SERVER_PORT",
            backend.local_addr().unwrap().port().to_string(),
        );
    let serve = async {
        let (mut socket, _) = backend.accept().await.unwrap();
        let mut frame = [0; 11];
        socket.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame, [0, 0, 0, 7, 7, 0, 0, 0, 1, 2, 3]);
        socket
            .write_all(&[0, 0, 0, 7, 8, 0, 0, 0, 3, 2, 1])
            .await
            .unwrap();
        assert_eq!(
            socket.read(&mut frame).await.unwrap(),
            0,
            "compile frame was forwarded"
        );
    };
    let (result, ()) = tokio::time::timeout(LIMIT, async {
        tokio::join!(
            crate::writer_process::async_output(&mut command, None),
            serve
        )
    })
    .await
    .expect("cache protocol did not finish");
    let output = result.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn managed_compiler_wrappers_are_executed_as_configured() {
    let tmp = tempfile::tempdir().unwrap();
    let wrapper = tmp.path().join("wrapper.cmd");
    fs::write(&wrapper, "@echo wrapped>\"%~1\"\r\n").unwrap();
    let mut command = helper(tmp.path(), "compiler-wrappers");
    command
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTC_WORKSPACE_WRAPPER", &wrapper);
    let output = crate::writer_process::output(&mut command, None).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(tmp.path().join("compiler-wrapped").is_file());
    assert!(tmp.path().join("workspace-wrapped").is_file());
}

#[test]
fn owner_crash_before_assignment_kills_the_suspended_process() {
    for role in ["pre-assignment-async", "pre-assignment-sync"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // No operation Job owns this launcher or its still-unassigned child.
        let mut owner = helper(root, role).spawn().unwrap();
        let child = live_tool(root);
        let (path, state) = intent(root);
        assert_eq!(state, "pending");
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert_eq!(wait_status(&child, LIMIT.as_millis() as u32), 0, "{role}");
        assert!(!root.join("ran").exists(), "{role}");
        assert_eq!(intent(root), (path, "pending".into()), "{role}");
    }
}

#[test]
fn nested_job_owner_crash_kills_tool_without_certifying_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // The owner itself starts in an outer job. Keep that job open throughout:
    // only loss of the inner job handle can account for the grandchild's death.
    let (mut owner, outer) =
        crate::win_job::WriterJob::spawn_sync(&mut helper(root, "owner"), None).unwrap();
    let tool = live_tool(root);
    let (path, state) = intent(root);
    assert_eq!(state, "pending");
    owner.kill().unwrap();
    owner.wait().unwrap();
    assert_eq!(wait_status(&tool, LIMIT.as_millis() as u32), 0);
    assert!(OutputLease::pre_clean(root).is_ok());
    assert_eq!(intent(root), (path, "pending".into()));
    drop(outer);
}
