//! `magi task add --urgent` (`Task::urgent`) must dispatch through an extra,
//! one-shot concurrency slot the moment the task is runnable, alongside
//! whatever `magi serve` already has in flight — never by pausing or waiting
//! for that other run to free its own ordinary slot. An ordinary
//! (non-urgent) task must see no change at all: it still waits for the
//! ordinary `[daemon] max_concurrent_runs` pool exactly as before.
//!
//! Both scenarios block a genuinely-running ordinary task's implement call on
//! a file marker (`common`'s `MOCK_BLOCK_SEAT`/`MOCK_BLOCK_DIR`, the same
//! mechanism `graph_park.rs` uses) rather than a fixed sleep, so the test
//! proves the second task's dispatch decision against a run that is actually
//! in flight and finishes in milliseconds once released.

mod common;

use std::time::Duration;

use common::seat_block::{
    PollOutcome, SeatBlock, poll_for_completion, poll_task_completion, poll_task_running,
    poll_while_running, task_ended,
};
use common::{Judges, fixture, home_lock};
use magi::daemon::{self, Opts, Stop};
use magi::queue::{PassCost, Queue, Source, Task, TaskPass, TaskStatus};

/// Write `config` to a `magi.toml` under `dir` and hand back the path, so
/// `Opts::config` can point the daemon at it explicitly rather than at
/// whatever layer stack `fx.repo` would otherwise resolve.
fn write_config(dir: &std::path::Path, config: &magi::config::Config) -> std::path::PathBuf {
    let path = dir.join("magi.toml");
    std::fs::write(&path, toml::to_string(config).expect("serialize config")).unwrap();
    path
}

/// One implementer, one reviewer, every housekeeping pass off — the
/// scheduling contract under test is between two tasks' dispatch, not the
/// panel or the janitor, and a bigger roster only adds process and worktree
/// churn while this test holds the process-wide test home lock.
fn daemon_config(fx: &common::Fixture) -> magi::config::Config {
    let mut config = fx.config.clone();
    config.graph.implementers = 1;
    config.graph.reviewers = 1;
    config.disk.min_free_bytes = 0;
    config.disk.auto_fold = false;
    config.disk.cache_limit_bytes = 0;
    config
}

common::e2e! {
async fn an_urgent_task_starts_alongside_an_already_running_task() {
    let home = home_lock().await;
    let mut fx = fixture(home, Judges::Unanimous, false);
    let block = SeatBlock::install(&mut fx, "impl-A", "implement");

    let config = daemon_config(&fx);
    let config_path = write_config(fx.tmp.path(), &config);
    let queue = Queue::open();

    let mut ordinary = Task::new(
        "ordinary task".to_owned(),
        "create note.txt".to_owned(),
        fx.repo.clone(),
        Source::Human,
    );
    queue.put(&mut ordinary).expect("file the ordinary task");

    let stop = Stop::new();
    let opts = Opts {
        repo: fx.repo.clone(),
        config: Some(config_path),
        once: false,
        poll: Duration::from_millis(200),
        worktrees_root: Some(fx.tmp.path().join("wt")),
        ..Opts::default()
    };
    let mut serve = tokio::spawn(daemon::serve_until(opts, stop.clone()));

    // The ordinary run's implement call is genuinely in flight, not merely
    // claimed - proven by the mock's own marker, the same proof
    // `graph_park.rs` uses.
    block
        .started(&mut serve, || task_ended(&queue, &ordinary.id))
        .await;
    assert_eq!(
        queue.get(&ordinary.id).unwrap().status,
        TaskStatus::Running,
        "the ordinary task is claimed and running before the urgent task exists"
    );

    let mut urgent = Task::new(
        "urgent task".to_owned(),
        "create note.txt".to_owned(),
        fx.repo.clone(),
        Source::Human,
    );
    urgent.urgent = true;
    queue.put(&mut urgent).expect("file the urgent task");

    // The urgent task dispatches through its own slot without waiting for the
    // ordinary run - still blocked on its own implement call - to finish.
    // `TaskStatus::Running` is written synchronously the moment `attempt`
    // claims and starts a run (`daemon::record`, right before `Runner::
    // execute` is even called) - unlike the daemon's own status file, which
    // is only refreshed on a multi-second heartbeat and so is not a fast or
    // reliable signal for a test to poll.
    poll_while_running(
        &mut serve,
        || {
            poll_task_running(&queue, &urgent.id)
                .watch(PollOutcome::from_failure(task_ended(&queue, &ordinary.id)))
        },
        "the urgent task never joined the blocked ordinary run in flight",
    )
    .await;
    assert_eq!(
        queue.get(&ordinary.id).unwrap().status,
        TaskStatus::Running,
        "the existing run was not touched, let alone restarted, by the urgent dispatch"
    );
    assert_eq!(queue.get(&ordinary.id).unwrap().runs.len(), 1);

    block.release();

    let is_complete = Task::has_awaiting_landing_cause;
    poll_for_completion(
        &mut serve,
        || {
            poll_task_completion(&queue, &ordinary.id, is_complete)
                .and(poll_task_completion(&queue, &urgent.id, is_complete))
        },
        "both tasks never reached Ready/awaiting-landing",
    )
    .await;

    stop.stop();
    tokio::time::timeout(Duration::from_secs(60), serve)
        .await
        .expect("the daemon loop did not stop in time")
        .expect("the daemon task panicked")
        .expect("the daemon loop returned an error");

    let after_ordinary = queue.get(&ordinary.id).unwrap();
    assert_eq!(
        after_ordinary.status,
        TaskStatus::Held,
        "{after_ordinary:?}"
    );
    assert!(
        after_ordinary.has_awaiting_landing_cause(),
        "{after_ordinary:?}"
    );
    assert_eq!(
        after_ordinary.runs.len(),
        1,
        "the ordinary run was never recompeted, only ever the one run: {after_ordinary:?}"
    );

    let after_urgent = queue.get(&urgent.id).unwrap();
    assert_eq!(after_urgent.status, TaskStatus::Held, "{after_urgent:?}");
    assert!(after_urgent.has_awaiting_landing_cause(), "{after_urgent:?}");
    assert_eq!(after_urgent.runs.len(), 1);
}
}

common::e2e! {
async fn an_ordinary_task_still_waits_for_the_ordinary_slot_to_free() {
    let home = home_lock().await;
    let mut fx = fixture(home, Judges::Unanimous, false);
    let block = SeatBlock::install(&mut fx, "impl-A", "implement");

    let config = daemon_config(&fx);
    let config_path = write_config(fx.tmp.path(), &config);
    let queue = Queue::open();

    let mut ordinary = Task::new(
        "ordinary task".to_owned(),
        "create note.txt".to_owned(),
        fx.repo.clone(),
        Source::Human,
    );
    queue.put(&mut ordinary).expect("file the ordinary task");

    let stop = Stop::new();
    let opts = Opts {
        repo: fx.repo.clone(),
        config: Some(config_path),
        once: false,
        poll: Duration::from_millis(200),
        worktrees_root: Some(fx.tmp.path().join("wt")),
        ..Opts::default()
    };
    let mut serve = tokio::spawn(daemon::serve_until(opts, stop.clone()));

    block
        .started(&mut serve, || task_ended(&queue, &ordinary.id))
        .await;

    // No `--urgent` this time: this task must sit `Queued` behind the
    // ordinary pool exactly as it always has, unaffected by the urgent slot
    // this change adds.
    let mut plain = Task::new(
        "second ordinary task".to_owned(),
        "create note.txt".to_owned(),
        fx.repo.clone(),
        Source::Human,
    );
    queue.put(&mut plain).expect("file the second task");

    // Wait for a real dispatch decision, not an assumed number of scans.
    // A scan includes disk and worker reconciliation and can take longer
    // than the configured sleep under concurrent test load.
    poll_for_completion(
        &mut serve,
        || {
            if let Some(reason) =
                task_ended(&queue, &ordinary.id).or_else(|| task_ended(&queue, &plain.id))
            {
                return PollOutcome::Failed(reason);
            }
            assert_eq!(
                queue.get(&plain.id).unwrap().status,
                TaskStatus::Queued,
                "an ordinary task must not dispatch while the one ordinary slot \
                 is already spent on the blocked task"
            );
            if daemon::read_status(&magi::run::home()).is_some_and(|status| {
                status
                    .dispatch_skips
                    .get(&plain.id)
                    .is_some_and(|reason| reason == "ordinary_capacity")
            }) {
                PollOutcome::Ready
            } else {
                PollOutcome::Pending
            }
        },
        "the daemon never observed the second task waiting for ordinary capacity",
    )
    .await;

    block.release();

    let is_complete = Task::has_awaiting_landing_cause;
    poll_for_completion(
        &mut serve,
        || {
            poll_task_completion(&queue, &ordinary.id, is_complete)
                .watch(poll_task_completion(&queue, &plain.id, is_complete))
        },
        "the ordinary task never finished",
    )
    .await;

    // Only now, with the ordinary slot free, does the second task get its
    // turn.
    poll_for_completion(
        &mut serve,
        || poll_task_completion(&queue, &plain.id, is_complete),
        "the second ordinary task never started once the slot freed",
    )
    .await;

    stop.stop();
    tokio::time::timeout(Duration::from_secs(60), serve)
        .await
        .expect("the daemon loop did not stop in time")
        .expect("the daemon task panicked")
        .expect("the daemon loop returned an error");

    let after_ordinary = queue.get(&ordinary.id).unwrap();
    assert_eq!(
        after_ordinary.status,
        TaskStatus::Held,
        "{after_ordinary:?}"
    );
    assert!(
        after_ordinary.has_awaiting_landing_cause(),
        "{after_ordinary:?}"
    );
    let after_plain = queue.get(&plain.id).unwrap();
    assert_eq!(after_plain.status, TaskStatus::Held, "{after_plain:?}");
    assert!(after_plain.has_awaiting_landing_cause(), "{after_plain:?}");
}
}

#[test]
fn poll_task_completion_accepts_expected_held_and_rejects_other_failures_from_one_snapshot() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let queue = Queue::at(tmp.path().to_path_buf());
    let repo = tmp.path().join("repo");

    let is_expected_hold = |t: &Task| {
        t.status == TaskStatus::Done
            || (t.status == TaskStatus::Held
                && t.hold_reason.as_deref() == Some("awaiting landing"))
    };

    // Queued / active first-attempt Running stay Pending.
    let mut task = Task::new("t".to_owned(), "do".to_owned(), repo.clone(), Source::Human);
    queue.put(&mut task).unwrap();
    assert_eq!(
        poll_task_completion(&queue, &task.id, is_expected_hold),
        PollOutcome::Pending
    );

    task.status = TaskStatus::Running;
    task.attempts = 1;
    queue.put(&mut task).unwrap();
    assert_eq!(
        poll_task_completion(&queue, &task.id, is_expected_hold),
        PollOutcome::Pending
    );

    // Transition to an expected Held state is Ready on the single snapshot.
    task.status = TaskStatus::Held;
    task.hold_reason = Some("awaiting landing".to_owned());
    queue.put(&mut task).unwrap();
    assert_eq!(
        poll_task_completion(&queue, &task.id, is_expected_hold),
        PollOutcome::Ready
    );

    // Any other Held reason is still caught as Failed with full diagnostics.
    task.hold_reason = Some("gate exploded".to_owned());
    queue.put(&mut task).unwrap();
    match poll_task_completion(&queue, &task.id, is_expected_hold) {
        PollOutcome::Failed(msg) => {
            assert!(msg.contains("status=Held"), "{msg}");
            assert!(msg.contains("gate exploded"), "{msg}");
        }
        other => panic!("expected Failed for unexpected Held, got {other:?}"),
    }

    // Blocked, Failed, Parked, retries (attempts > 1), and settled passes fail.
    for status in [TaskStatus::Failed, TaskStatus::Blocked, TaskStatus::Parked] {
        task.status = status;
        task.hold_reason = None;
        queue.put(&mut task).unwrap();
        assert!(
            matches!(
                poll_task_completion(&queue, &task.id, is_expected_hold),
                PollOutcome::Failed(_)
            ),
            "expected Failed for {status:?}"
        );
    }

    task.status = TaskStatus::Running;
    task.attempts = 2;
    queue.put(&mut task).unwrap();
    assert!(matches!(
        poll_task_completion(&queue, &task.id, is_expected_hold),
        PollOutcome::Failed(_)
    ));

    task.attempts = 1;
    task.passes.push(TaskPass {
        run: "run-1".to_owned(),
        pass_index: 0,
        cost: PassCost::Spent,
        attempts_after: 1,
        started_at: None,
        settled_at: jiff::Timestamp::now(),
        parked: None,
    });
    queue.put(&mut task).unwrap();
    assert!(matches!(
        poll_task_completion(&queue, &task.id, is_expected_hold),
        PollOutcome::Failed(_)
    ));

    // Done is Ready when accepted by the predicate, and Failed if the predicate rejects it.
    task.passes.clear();
    task.status = TaskStatus::Done;
    queue.put(&mut task).unwrap();
    assert_eq!(
        poll_task_completion(&queue, &task.id, is_expected_hold),
        PollOutcome::Ready
    );
    assert!(matches!(
        poll_task_completion(&queue, &task.id, |t| t.status == TaskStatus::Held),
        PollOutcome::Failed(msg) if msg.contains("status=Done")
    ));

    // Missing task surfaces a queue load error as Failed.
    match poll_task_completion(&queue, "nonexistent-task", is_expected_hold) {
        PollOutcome::Failed(msg) => assert!(msg.contains("could not load task"), "{msg}"),
        other => panic!("expected Failed for missing task, got {other:?}"),
    }
}

#[test]
fn poll_outcome_combinators_and_running_checks_preserve_failure_precedence() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let queue = Queue::at(tmp.path().to_path_buf());
    let repo = tmp.path().join("repo");

    let is_expected_hold = |t: &Task| {
        t.status == TaskStatus::Done
            || (t.status == TaskStatus::Held
                && t.hold_reason.as_deref() == Some("awaiting landing"))
    };

    let mut target = Task::new(
        "target".to_owned(),
        "do".to_owned(),
        repo.clone(),
        Source::Human,
    );
    target.status = TaskStatus::Held;
    target.hold_reason = Some("awaiting landing".to_owned());
    queue.put(&mut target).unwrap();

    let mut watched = Task::new("watched".to_owned(), "do".to_owned(), repo, Source::Human);
    watched.status = TaskStatus::Held;
    watched.hold_reason = Some("unexpected hold".to_owned());
    queue.put(&mut watched).unwrap();

    // Watched failure still wins even when the target task is already Ready.
    let combined = poll_task_completion(&queue, &target.id, is_expected_hold)
        .watch(poll_task_completion(&queue, &watched.id, is_expected_hold));
    assert!(matches!(
        combined,
        PollOutcome::Failed(msg) if msg.contains("unexpected hold")
    ));

    // If the watched task also reached an expected Held state, Ready is preserved.
    watched.hold_reason = Some("awaiting landing".to_owned());
    queue.put(&mut watched).unwrap();
    let combined = poll_task_completion(&queue, &target.id, is_expected_hold)
        .watch(poll_task_completion(&queue, &watched.id, is_expected_hold));
    assert_eq!(combined, PollOutcome::Ready);

    // PollOutcome::all surfaces failure even when earlier entries are Pending.
    assert_eq!(
        PollOutcome::all([
            PollOutcome::Pending,
            PollOutcome::Ready,
            PollOutcome::Failed("boom".to_owned()),
        ]),
        PollOutcome::Failed("boom".to_owned())
    );
    assert_eq!(
        PollOutcome::all([PollOutcome::Ready, PollOutcome::Pending]),
        PollOutcome::Pending
    );
    assert_eq!(
        PollOutcome::all([PollOutcome::Ready, PollOutcome::Ready]),
        PollOutcome::Ready
    );

    // poll_task_running checks settlement and status on a single snapshot.
    watched.status = TaskStatus::Queued;
    watched.hold_reason = None;
    watched.attempts = 0;
    queue.put(&mut watched).unwrap();
    assert_eq!(poll_task_running(&queue, &watched.id), PollOutcome::Pending);

    watched.status = TaskStatus::Running;
    watched.attempts = 1;
    queue.put(&mut watched).unwrap();
    assert_eq!(poll_task_running(&queue, &watched.id), PollOutcome::Ready);

    watched.attempts = 2;
    queue.put(&mut watched).unwrap();
    assert!(matches!(
        poll_task_running(&queue, &watched.id),
        PollOutcome::Failed(msg) if msg.contains("attempts=2")
    ));

    // poll_while_running still reports an early run exit ahead of PollOutcome::Ready.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async {
            let mut run = Box::pin(async { Err::<(), &str>("daemon crashed") });
            poll_while_running(&mut run, || PollOutcome::Ready, "wait failed").await;
        });
    }))
    .expect_err("must panic when run finishes early");
    let msg = err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| err.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(msg.contains("daemon crashed"), "{msg}");
}
