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

/// The operation's own record while it is unfinished, or `None` once it was
/// folded into the checkout summary (which is what completion leaves).
fn intent(root: &Path) -> (Option<PathBuf>, serde_json::Value) {
    let dir = root.join("writer-intents");
    let mut records = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.extension().is_some_and(|s| s == "json")
                && p.file_name() != Some("completed.json".as_ref())
        });
    let worktree = root.join("worktree").canonicalize().unwrap();
    let same =
        |v: &serde_json::Value| Path::new(v.as_str().unwrap()).canonicalize().unwrap() == worktree;
    if let Some(path) = records.next() {
        assert!(
            records.next().is_none(),
            "expected one intent per invocation"
        );
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["version"], 2);
        assert!(same(&json["worktree"]), "{json}");
        assert_ne!(json["state"], "complete", "complete record left unfolded");
        return (Some(path), json["state"].clone());
    }
    let (checkout, _) = summary(root);
    assert!(same(&checkout["worktree"]), "{checkout}");
    (None, "complete".into())
}

/// The single checkout entry of the completed-operation summary, and its
/// containment verdict.
fn summary(root: &Path) -> (serde_json::Value, String) {
    let bytes = fs::read(root.join("writer-intents").join("completed.json"))
        .expect("writer intent must precede execution");
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let [checkout] = json["checkouts"].as_array().unwrap().as_slice() else {
        panic!("expected one checkout: {json}");
    };
    let containment = checkout["containment"].as_str().unwrap().to_owned();
    (checkout.clone(), containment)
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
    assert_eq!(intent(a.path()), (None, "complete".into()));
    assert!(!path.unwrap().exists(), "folded record was not removed");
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
    assert_eq!(intent(root), (None, "complete".into()));
    assert!(!path.unwrap().exists(), "folded record was not removed");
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
fn compiler_wrappers_run_unchanged_and_mark_containment_not_proven() {
    let tmp = tempfile::tempdir().unwrap();
    let worktree = tmp.path().join("worktree");
    fs::create_dir(&worktree).unwrap();
    let wrapper = tmp.path().join("wrapper.cmd");
    fs::write(&wrapper, "@echo wrapped>\"%~1\"\r\n").unwrap();
    let mut command = helper(tmp.path(), "compiler-wrappers");
    command
        .env("RUSTC_WRAPPER", &wrapper)
        .env("RUSTC_WORKSPACE_WRAPPER", &wrapper)
        .env("SCCACHE_SERVER_PORT", "4226");
    let scope = Some(WriterScope {
        run_dir: tmp.path(),
        worktree: &worktree,
    });
    let output = crate::writer_process::output(&mut command, scope).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(tmp.path().join("compiler-wrapped").is_file());
    assert!(tmp.path().join("workspace-wrapped").is_file());
    assert_eq!(intent(tmp.path()), (None, "complete".into()));
    let (checkout, containment) = summary(tmp.path());
    assert_eq!(containment, "not_proven");
    let reasons = checkout["reasons"].to_string();
    for name in [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "SCCACHE_SERVER_PORT",
    ] {
        assert!(reasons.contains(name), "{reasons}");
    }
}

#[test]
fn cargo_configuration_wrapper_marks_containment_not_proven() {
    let tmp = tempfile::tempdir().unwrap();
    let worktree = tmp.path().join("worktree");
    fs::create_dir_all(worktree.join("nested/.cargo")).unwrap();
    let config = worktree.join("nested/.cargo/config.toml");
    let mut command = Command::new("git");
    command.current_dir(worktree.join("nested"));
    let clean = crate::writer_intent::unproven_reasons(&command, &worktree);

    fs::write(&config, "[build]\nrustc-wrapper = \"sccache\"\n").unwrap();
    let reasons = crate::writer_intent::unproven_reasons(&command, &worktree);
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("config.toml") && r.contains("build.rustc-wrapper")),
        "{reasons:?}"
    );
    fs::write(&config, "[env]\nRUSTC_WORKSPACE_WRAPPER = \"w\"\n").unwrap();
    let reasons = crate::writer_intent::unproven_reasons(&command, &worktree);
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("env.RUSTC_WORKSPACE_WRAPPER")),
        "{reasons:?}"
    );
    fs::write(&config, "not = [toml").unwrap();
    let reasons = crate::writer_intent::unproven_reasons(&command, &worktree);
    assert!(
        reasons.iter().any(|r| r.contains("cannot parse")),
        "{reasons:?}"
    );
    // Removing the setting makes the same command as provable as before.
    fs::write(&config, "[build]\njobs = 2\n").unwrap();
    assert_eq!(
        crate::writer_intent::unproven_reasons(&command, &worktree),
        clean
    );
    // An explicit override on the command is seen too, even an empty one
    // masking nothing: only a non-empty wrapper counts.
    command.env("CARGO_BUILD_RUSTC_WRAPPER", "");
    assert_eq!(
        crate::writer_intent::unproven_reasons(&command, &worktree),
        clean
    );
    command.env("cargo_build_rustc_wrapper", "w");
    assert!(
        crate::writer_intent::unproven_reasons(&command, &worktree)
            .iter()
            .any(|r| r.contains("CARGO_BUILD_RUSTC_WRAPPER"))
    );
}

#[tokio::test]
async fn failed_launch_completes_its_intent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let worktree = root.join("worktree");
    fs::create_dir(&worktree).unwrap();
    let scope = WriterScope {
        run_dir: root,
        worktree: &worktree,
    };
    let missing = root.join("no-such-program.exe");
    assert!(crate::writer_process::status(&mut Command::new(&missing), Some(scope)).is_err());
    assert_eq!(intent(root), (None, "complete".into()));
    let mut command = tokio::process::Command::new(&missing);
    assert!(
        crate::writer_process::async_output(&mut command, Some(scope))
            .await
            .is_err()
    );
    assert_eq!(intent(root), (None, "complete".into()));
}

#[test]
fn compaction_keeps_unfinished_and_unknown_records() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let worktree = root.join("worktree");
    fs::create_dir(&worktree).unwrap();
    let dir = root.join("writer-intents");
    fs::create_dir(&dir).unwrap();
    // A crashed writer's record, a future format and a torn file.
    let pending = dir.join("crashed.json");
    fs::write(
        &pending,
        serde_json::json!({
            "version": 2, "worktree": worktree, "checkout_id": null, "state": "pending",
            "containment": "proven", "reasons": []
        })
        .to_string(),
    )
    .unwrap();
    let future = dir.join("future.json");
    fs::write(&future, r#"{"version":3,"state":"complete"}"#).unwrap();
    let torn = dir.join("torn.json");
    fs::write(&torn, "{").unwrap();
    let scope = || {
        Some(WriterScope {
            run_dir: root,
            worktree: &worktree,
        })
    };
    let mut wrapped = Command::new("cmd");
    wrapped.args(["/c", "exit 0"]).env("RUSTC_WRAPPER", "w");
    assert!(
        crate::writer_process::status(&mut wrapped, scope())
            .unwrap()
            .success()
    );
    // A later proven operation does not clear the earlier verdict.
    for _ in 0..3 {
        let mut plain = Command::new("cmd");
        plain.args(["/c", "exit 0"]).env_remove("RUSTC_WRAPPER");
        assert!(
            crate::writer_process::status(&mut plain, scope())
                .unwrap()
                .success()
        );
    }
    let mut names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["completed.json", "crashed.json", "future.json", "torn.json"]
    );
    assert_eq!(summary(root).1, "not_proven");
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
