//! End-to-end scheduler tests for owner-selected immediate execution:
//! 1. Multiple immediate tasks dispatch on the next poll even when both the
//!    ordinary and urgent lanes are saturated, without parking or cancelling
//!    existing workers, while additional ordinary/urgent tasks stay queued.
//! 2. Replacing the scheduler process preserves live ordinary and immediate
//!    reservations, prevents duplicate execution, keeps ordinary concurrency
//!    bounded, and lets a new immediate task dispatch after restart.

mod common;

use std::fs::File;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use common::seat_block::{
    PollOutcome, SeatBlock, poll_task_running, poll_while_running, task_completion_outcome,
    task_ended,
};
use common::{Judges, fixture, home_lock, magi_cli};
use magi::daemon::{self, Opts, Stop};
use magi::queue::{Queue, RunOverrides, Source, Task, TaskStatus};
use magi::run::{RunState, RunStatus};

fn write_config(dir: &Path, config: &magi::config::Config) -> std::path::PathBuf {
    let path = dir.join("magi.toml");
    std::fs::write(&path, toml::to_string(config).expect("serialize config")).unwrap();
    path
}

fn daemon_config(fx: &common::Fixture) -> magi::config::Config {
    let mut config = fx.config.clone();
    config.graph.implementers = 1;
    config.graph.reviewers = 1;
    config.disk.min_free_bytes = 0;
    config.disk.auto_fold = false;
    config.disk.cache_limit_bytes = 0;
    config.daemon.max_concurrent_runs = 1;
    config.daemon.max_deputies = 0;
    config.daemon.release_stall_minutes = 0;
    config.repos.fetch_interval = 0;
    let roster: Vec<_> = config.agents.iter().map(|a| a.id.clone()).collect();
    config.roles.implementers = roster.clone();
    config.roles.reviewers = roster.clone();
    config.roles.judges = roster;
    let mut conductor = config.agents[0].clone();
    conductor.id = "neutral-conductor".into();
    conductor.command = vec![
        "sh".into(),
        "-c".into(),
        "printf '%s\\n' '{\"decisions\":[]}'".into(),
    ];
    config.roles.conductor = Some(conductor.id.as_str().into());
    config.agents.push(conductor);
    config
}

fn file_task(
    queue: &Queue,
    repo: &Path,
    config: &Path,
    title: &str,
    urgent: bool,
    immediate: bool,
) -> Task {
    let mut task = Task::new(
        title.to_owned(),
        "create note.txt".to_owned(),
        repo.to_path_buf(),
        Source::Human,
    );
    task.solo = true;
    task.urgent = urgent;
    task.immediate = immediate;
    task.overrides = Some(RunOverrides {
        config: Some(config.to_path_buf()),
        merge: Some("none".into()),
        ..RunOverrides::default()
    });
    queue.put(&mut task).unwrap();
    task
}

/// A scheduler milestone can span several real runs and Git operations. Bound
/// stalls tightly, but allow more total time under concurrent test load.
fn progress_check<'a>(
    home: &'a Path,
    queue: &'a Queue,
    tasks: &'a [&Task],
    stall: Duration,
    outcome: impl Fn(usize, &Task) -> PollOutcome + 'a,
) -> impl FnMut() -> PollOutcome + 'a {
    let mut check = progress_check_at(
        home,
        queue,
        tasks,
        Duration::from_millis(250),
        stall,
        Instant::now(),
        outcome,
    );
    move || check(Instant::now())
}

fn progress_check_at<'a>(
    home: &'a Path,
    queue: &'a Queue,
    tasks: &'a [&Task],
    sample_interval: Duration,
    stall: Duration,
    start: Instant,
    outcome: impl Fn(usize, &Task) -> PollOutcome + 'a,
) -> impl FnMut(Instant) -> PollOutcome + 'a {
    #[derive(Debug, Default)]
    struct Progress {
        task: Option<(TaskStatus, usize, usize, usize)>,
        run: Option<(String, RunStatus, usize)>,
        control: Option<magi::worker::Control>,
        worker: Option<(String, magi::worker::Status)>,
    }
    let mut observed: Vec<_> = tasks.iter().map(|_| Progress::default()).collect();
    let mut interrupt_state: Option<String> = None;
    let absolute_limit = stall * 4;
    let mut last_progress = start;
    let mut next_sample = start;
    move |now| {
        if now < next_sample && now.duration_since(start) < absolute_limit {
            return PollOutcome::Pending;
        }
        next_sample = now + sample_interval;
        // Only track durable state transitions (never wall-clock heartbeats or
        // poll counters like `updated_at` / `daemon.polls`) so a wedged
        // scheduler still triggers the stall bound.
        let current_interrupt = std::fs::read_to_string(home.join("scheduler-interrupt.json")).ok();
        if current_interrupt != interrupt_state {
            interrupt_state = current_interrupt;
            last_progress = now;
        }
        let active_workers = magi::worker::observe_active(home).ok();
        let mut result = PollOutcome::Ready;
        for (i, (task, previous)) in tasks.iter().zip(&mut observed).enumerate() {
            let Ok(task) = queue.get(&task.id) else {
                result = result.and(PollOutcome::Pending);
                continue;
            };
            let current = (
                task.status,
                task.attempts,
                task.runs.len(),
                task.passes.len(),
            );
            if previous.task != Some(current) {
                previous.task = Some(current);
                last_progress = now;
            }
            if let Some(run) = task.runs.last().and_then(|id| RunState::load(id).ok()) {
                let current = (run.id, run.status, run.events.len());
                if previous.run.as_ref().is_none_or(|old| {
                    old.0 != current.0
                        || current.2 > old.2
                        || (current.2 == old.2 && current.1 != old.1)
                }) {
                    previous.run = Some(current);
                    last_progress = now;
                }
            }
            let key = format!("task:{}", task.id);
            if let Ok(control) = magi::worker::control(home, &key)
                && previous.control != control
            {
                previous.control = control;
                last_progress = now;
            }
            if let Some(jobs) = active_workers.as_ref() {
                let worker = jobs
                    .iter()
                    .find(|job| job.key == key)
                    .map(|job| (job.id.clone(), job.status));
                if previous.worker != worker {
                    previous.worker = worker;
                    last_progress = now;
                }
            }
            result = result.and(outcome(i, &task));
        }
        if result == PollOutcome::Pending {
            let reason = if now.duration_since(start) >= absolute_limit {
                format!("scheduler wait exceeded absolute limit of {absolute_limit:?}")
            } else if now.duration_since(last_progress) >= stall {
                format!("no scheduler progress for {stall:?}")
            } else {
                return result;
            };
            return PollOutcome::Failed(format_progress_diagnostic(
                home,
                queue,
                tasks,
                &reason,
                &observed,
                interrupt_state.as_deref(),
            ));
        }
        result
    }
}

fn format_progress_diagnostic(
    home: &Path,
    queue: &Queue,
    tasks: &[&Task],
    reason: &str,
    observed: &[impl std::fmt::Debug],
    interrupt_state: Option<&str>,
) -> String {
    let workers = match magi::worker::observe_active(home) {
        Ok(jobs) => jobs
            .into_iter()
            .map(|job| {
                format!(
                    "{}(kind={}, key={}, status={}, pid={:?})",
                    job.id, job.kind, job.key, job.status, job.pid
                )
            })
            .collect::<Vec<_>>()
            .join(", "),
        Err(err) => format!("<error: {err:#}>"),
    };
    let daemon_status = daemon::read_status(home).map(|r| {
        format!(
            "pid={:?} polls={} idle={} current={:?} skips={:?} wait={:?}",
            r.pid, r.polls, r.idle, r.current, r.dispatch_skips, r.dispatch_wait
        )
    });
    let task_details = tasks
        .iter()
        .map(|spec| {
            let key = format!("task:{}", spec.id);
            let control = magi::worker::control(home, &key)
                .map(|c| format!("{c:?}"))
                .unwrap_or_else(|err| format!("<error: {err:#}>"));
            match queue.get(&spec.id) {
                Ok(task) => {
                    let run_summary = match task.runs.last() {
                        Some(id) => match RunState::load(id) {
                            Ok(run) => format!(
                                "run={} status={:?} parked={} driver_exited={} events={} last_event={:?}",
                                run.id,
                                run.status,
                                run.parked,
                                run.driver_exited,
                                run.events.len(),
                                run.events.last()
                            ),
                            Err(err) => format!("run={id} <load error: {err:#}>"),
                        },
                        None => "run=<none>".to_owned(),
                    };
                    format!(
                        "{}({}) status={:?} attempts={} runs={:?} passes={:?} control={} last_error={:?} park_reason={:?} hold_reason={:?} block_reason={:?} ({run_summary})",
                        task.title,
                        task.id,
                        task.status,
                        task.attempts,
                        task.runs,
                        task.passes,
                        control,
                        task.last_error,
                        task.park_reason,
                        task.hold_reason,
                        task.block_reason
                    )
                }
                Err(err) => format!("{}({}) <queue error: {err:#}> control={control}", spec.title, spec.id),
            }
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "{reason}: observed={observed:?}; interrupt={}; daemon={daemon_status:?}; active_workers=[{workers}]; tasks=[{task_details}]",
        interrupt_state.unwrap_or("<missing>"),
    )
}

fn awaiting_landing(_: usize, task: &Task) -> PollOutcome {
    task_completion_outcome(task, Task::has_awaiting_landing_cause)
}

common::e2e! {
async fn multiple_immediate_tasks_dispatch_while_ordinary_and_urgent_lanes_are_saturated() {
    let home = home_lock().await;
    let mut fx = fixture(home, Judges::Unanimous, false);
    let block = SeatBlock::install(&mut fx, "impl-A", "implement");
    let config = daemon_config(&fx);
    let config_path = write_config(fx.tmp.path(), &config);
    let queue = Queue::open();
    let magi_home = magi::run::home();

    // 1. Saturate the single ordinary lane.
    let ordinary_1 = file_task(&queue, &fx.repo, &config_path, "ordinary-1", false, false);

    let stop = Stop::new();
    let opts = Opts {
        repo: fx.repo.clone(),
        config: Some(config_path.clone()),
        once: false,
        poll: Duration::from_millis(20),
        merge: Some("none".into()),
        worktrees_root: Some(fx.tmp.path().join("wt")),
        ..Opts::default()
    };
    let mut serve = tokio::spawn(daemon::serve_until(opts, stop.clone()));

    block
        .started(&mut serve, || task_ended(&queue, &ordinary_1.id))
        .await;
    assert_eq!(queue.get(&ordinary_1.id).unwrap().status, TaskStatus::Running);

    // 2. Saturate the single urgent lane.
    let urgent_1 = file_task(&queue, &fx.repo, &config_path, "urgent-1", true, false);
    poll_while_running(
        &mut serve,
        || {
            poll_task_running(&queue, &urgent_1.id)
                .watch(PollOutcome::from_failure(task_ended(&queue, &ordinary_1.id)))
        },
        "urgent-1 never joined ordinary-1 in flight",
    )
    .await;

    // 3. Queue a second ordinary and a second urgent task (both must wait)
    //    plus TWO immediate tasks (both must dispatch immediately!).
    let ordinary_2 = file_task(&queue, &fx.repo, &config_path, "ordinary-2", false, false);
    let urgent_2 = file_task(&queue, &fx.repo, &config_path, "urgent-2", true, false);
    let imm_1 = file_task(&queue, &fx.repo, &config_path, "immediate-1", false, true);
    let imm_2 = file_task(&queue, &fx.repo, &config_path, "immediate-2", true, true);

    poll_while_running(
        &mut serve,
        || {
            poll_task_running(&queue, &imm_1.id)
                .and(poll_task_running(&queue, &imm_2.id))
                .watch(PollOutcome::from_failure(task_ended(&queue, &ordinary_1.id)))
                .watch(PollOutcome::from_failure(task_ended(&queue, &urgent_1.id)))
        },
        "both immediate tasks never dispatched while ordinary and urgent lanes were saturated",
    )
    .await;

    // Existing ordinary and urgent runs remain untouched (not parked/cancelled/restarted).
    assert_eq!(queue.get(&ordinary_1.id).unwrap().status, TaskStatus::Running);
    assert_eq!(queue.get(&ordinary_1.id).unwrap().runs.len(), 1);
    assert_eq!(queue.get(&urgent_1.id).unwrap().status, TaskStatus::Running);
    assert_eq!(queue.get(&urgent_1.id).unwrap().runs.len(), 1);

    // Extra ordinary and urgent tasks MUST still be Queued while their lanes are full.
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            queue.get(&ordinary_2.id).unwrap().status,
            TaskStatus::Queued,
            "ordinary-2 must keep waiting for the occupied ordinary lane"
        );
        assert_eq!(
            queue.get(&urgent_2.id).unwrap().status,
            TaskStatus::Queued,
            "urgent-2 must keep waiting for the occupied urgent lane"
        );
    }

    // Verify persisted reservation lanes via shared read-only AdmissionSnapshot.
    let snap = daemon::AdmissionSnapshot::capture(&magi_home, jiff::Timestamp::now());
    let adm_imm1 = snap.evaluate(&queue.get(&imm_1.id).unwrap(), &queue, None, &magi_home);
    let adm_imm2 = snap.evaluate(&queue.get(&imm_2.id).unwrap(), &queue, None, &magi_home);
    let adm_ord1 = snap.evaluate(&queue.get(&ordinary_1.id).unwrap(), &queue, None, &magi_home);
    let adm_urg1 = snap.evaluate(&queue.get(&urgent_1.id).unwrap(), &queue, None, &magi_home);
    assert_eq!(adm_imm1.reservation_lane, Some("immediate"));
    assert_eq!(adm_imm2.reservation_lane, Some("immediate"));
    assert_eq!(adm_ord1.reservation_lane, Some("ordinary"));
    assert_eq!(adm_urg1.reservation_lane, Some("urgent"));

    block.release();

    let all_tasks = [&ordinary_1, &urgent_1, &ordinary_2, &urgent_2, &imm_1, &imm_2];
    poll_while_running(
        &mut serve,
        progress_check(&magi_home, &queue, &all_tasks, Duration::from_secs(180), awaiting_landing),
        "task failed after release",
    )
    .await;

    stop.stop();
    tokio::time::timeout(Duration::from_secs(60), serve)
        .await
        .expect("daemon did not stop in time")
        .expect("daemon task panicked")
        .expect("daemon returned error");

    for t in all_tasks {
        let saved = queue.get(&t.id).unwrap();
        assert!(saved.has_awaiting_landing_cause(), "{saved:?}");
        assert_eq!(saved.runs.len(), 1, "no duplicate runs for {}", t.title);
    }
}
}

struct Process(Child);

impl Process {
    fn stop(&mut self) {
        self.0.kill().expect("stop dispatcher");
        self.0.wait().expect("reap dispatcher");
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_scheduler(home: &Path, repo: &Path, config: &Path, log: &Path) -> Process {
    let output = File::create(log).unwrap();
    let child = magi_cli(home)
        .args(["serve", "--poll", "1", "--repo"])
        .arg(repo)
        .arg("--config")
        .arg(config)
        .arg("--merge")
        .arg("none")
        .stdin(Stdio::null())
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .spawn()
        .expect("start real scheduler");
    Process(child)
}

async fn wait_for_scheduler(
    process: &mut Process,
    mut check: impl FnMut() -> PollOutcome,
    what: &str,
) {
    poll_while_running(
        &mut std::future::pending::<()>(),
        || {
            if let Some(status) = process.0.try_wait().expect("inspect scheduler") {
                return PollOutcome::Failed(format!("scheduler exited: {status}"));
            }
            check()
        },
        what,
    )
    .await;
}

common::e2e! {
async fn interrupt_rescans_after_first_ordinary_reservation() {
    let home = home_lock().await;
    let mut fx = fixture(home, Judges::Unanimous, false);
    let block = SeatBlock::install(&mut fx, "impl-A", "implement");
    let mut config = daemon_config(&fx);
    // This scenario verifies interrupt rescan, park/refund, exclusive interrupt
    // execution, and ordinary resume rather than review rounds; skipping review
    // avoids redundant reviewer worktrees and shell startup per run.
    config.graph.review_rounds = 0;
    config.daemon.max_concurrent_runs = 2;
    config.daemon.pause_for_interrupts = true;
    let config_path = write_config(fx.tmp.path(), &config);
    let queue = Queue::open();
    let ordinary = file_task(&queue, &fx.repo, &config_path, "ordinary", false, false);
    let mut marked = file_task(&queue, &fx.repo, &config_path, "interrupt", false, false);
    marked.priority = ordinary.priority - 1;
    marked.interrupt = true;
    queue.put(&mut marked).unwrap();

    let magi_home = magi::run::home();
    let stop = Stop::new();
    let opts = Opts {
        repo: fx.repo.clone(),
        config: Some(config_path),
        poll: Duration::from_millis(20),
        merge: Some("none".into()),
        worktrees_root: Some(fx.tmp.path().join("wt")),
        ..Opts::default()
    };
    let mut serve = tokio::spawn(daemon::serve_until(opts, stop.clone()));
    let interrupt_state = magi_home.join("scheduler-interrupt.json");
    let ordinary_key = format!("task:{}", ordinary.id);
    let tasks = [&ordinary, &marked];
    let park_requested = progress_check(
        &magi_home,
        &queue,
        &tasks,
        Duration::from_secs(90),
        |i, task| {
            if i == 0 {
                // Wait for delivery to the worker's pause handle, not just
                // publication of the request, before releasing the seat.
                let delivered = magi::worker::observe_active(&magi_home).unwrap().iter().any(|job| {
                    job.key == ordinary_key
                        && magi_home.join("worker-parks").join(format!("{}.ack", job.id)).exists()
                });
                if delivered || task.status == TaskStatus::Parked {
                    PollOutcome::Ready
                } else if matches!(task.status, TaskStatus::Queued | TaskStatus::Running) {
                    PollOutcome::Pending
                } else {
                    PollOutcome::Failed(format!(
                        "ordinary settled before park request: {:?}: {:?}",
                        task.status, task.last_error
                    ))
                }
            } else if !interrupt_state.exists() && task.status == TaskStatus::Running {
                PollOutcome::Failed("interrupt dispatched without parking ordinary".into())
            } else if matches!(task.status, TaskStatus::Queued | TaskStatus::Running) {
                PollOutcome::Ready
            } else {
                PollOutcome::Failed(format!(
                    "interrupt settled before park request: {:?}: {:?}",
                    task.status, task.last_error
                ))
            }
        },
    );
    poll_while_running(&mut serve, park_requested, "ordinary park request").await;
    assert!(interrupt_state.exists(), "interrupt dispatched without a park sequence");
    block.release();
    let completion = progress_check(
        &magi_home,
        &queue,
        &tasks,
        Duration::from_secs(90),
        |i, task| {
            if i == 1 {
                return awaiting_landing(i, task);
            }
            match task.status {
                _ if task.has_awaiting_landing_cause() => PollOutcome::Ready,
                TaskStatus::Running | TaskStatus::Queued | TaskStatus::Parked => {
                    PollOutcome::Pending
                }
                status => {
                    PollOutcome::Failed(format!("ordinary: {status:?}: {:?}", task.last_error))
                }
            }
        },
    );
    poll_while_running(&mut serve, completion, "interrupt completion and ordinary resume").await;
    stop.stop();
    tokio::time::timeout(Duration::from_secs(60), serve)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ordinary = queue.get(&ordinary.id).unwrap();
    let marked = queue.get(&marked.id).unwrap();
    assert_eq!((ordinary.attempts, marked.attempts), (1, 1));
    assert_eq!((ordinary.runs.len(), marked.runs.len()), (1, 1));
    let [park, resume] = ordinary.passes.as_slice() else {
        panic!("unexpected ordinary passes: {:?}", ordinary.passes);
    };
    let [interrupt] = marked.passes.as_slice() else {
        panic!("unexpected interrupt passes: {:?}", marked.passes);
    };
    assert_eq!(park.run, ordinary.runs[0]);
    assert_eq!(resume.run, park.run);
    assert!(matches!(park.parked, Some(magi::run::ParkCause::Interrupt { .. })));
    assert_eq!(park.attempts_after, 0);
    assert!(park.settled_at <= interrupt.started_at.unwrap());
    assert!(interrupt.settled_at <= resume.started_at.unwrap());
}
}

common::e2e! {
async fn scheduler_restart_preserves_immediate_and_ordinary_lanes_without_duplication() {
    let home = home_lock().await;
    let mut fx = fixture(home, Judges::Unanimous, false);
    let block = SeatBlock::install(&mut fx, "impl-A", "implement");
    let config = daemon_config(&fx);
    let config_path = write_config(fx.tmp.path(), &config);
    let magi_home = magi::run::home();
    let queue = Queue::open();

    let ordinary = file_task(&queue, &fx.repo, &config_path, "ordinary-restart", false, false);
    let imm_1 = file_task(&queue, &fx.repo, &config_path, "immediate-restart-1", false, true);

    let mut old = spawn_scheduler(
        &magi_home,
        &fx.repo,
        &config_path,
        &fx.tmp.path().join("old-imm.log"),
    );

    let starting = [&ordinary, &imm_1];
    wait_for_scheduler(
        &mut old,
        progress_check(&magi_home, &queue, &starting, Duration::from_secs(90), |_, task| {
            task_completion_outcome(task, |t| {
                block.started_path().exists()
                    && t.status == TaskStatus::Running
                    && t.runs
                        .first()
                        .and_then(|id| RunState::load(id).ok())
                        .and_then(|state| state.driver_pid)
                        .is_some()
            })
        }),
        "both ordinary and immediate-1 drivers to start",
    )
    .await;

    let ord_run_id = queue.get(&ordinary.id).unwrap().runs[0].clone();
    let imm_run_id = queue.get(&imm_1.id).unwrap().runs[0].clone();
    let ord_pid = RunState::load(&ord_run_id).unwrap().driver_pid.unwrap();
    let imm_pid = RunState::load(&imm_run_id).unwrap().driver_pid.unwrap();

    // Kill the old scheduler; independent workers must keep their claims and reservations.
    old.stop();
    assert!(queue.claim(&ordinary.id).is_err());
    assert!(queue.claim(&imm_1.id).is_err());
    let _ = std::fs::remove_file(magi_home.join("daemon.json"));

    // File another ordinary task (must wait) and another immediate task (must dispatch after restart).
    let ordinary_after = file_task(&queue, &fx.repo, &config_path, "ordinary-after", false, false);
    let imm_2 = file_task(&queue, &fx.repo, &config_path, "immediate-restart-2", false, true);

    let mut new = spawn_scheduler(
        &magi_home,
        &fx.repo,
        &config_path,
        &fx.tmp.path().join("new-imm.log"),
    );

    let new_pid = new.0.id();
    let adopting = [&ordinary, &imm_1, &imm_2];
    wait_for_scheduler(
        &mut new,
        progress_check(&magi_home, &queue, &adopting, Duration::from_secs(90), |_, task| {
            task_completion_outcome(task, |t| {
                t.status == TaskStatus::Running
                    && daemon::read_status(&magi_home).is_some_and(|r| {
                        r.pid == Some(new_pid)
                            && r.polls >= 2
                            && r.current.iter().any(|c| c.task == ordinary.id)
                            && r.current.iter().any(|c| c.task == imm_1.id)
                    })
            })
        }),
        "new scheduler to adopt both reservations and dispatch immediate-2",
    )
    .await;

    // Neither adopted task was duplicated or restarted, and ordinary_after still waits.
    assert_eq!(RunState::load(&ord_run_id).unwrap().driver_pid, Some(ord_pid));
    assert_eq!(RunState::load(&imm_run_id).unwrap().driver_pid, Some(imm_pid));
    assert_eq!(queue.get(&ordinary.id).unwrap().attempts, 1);
    assert_eq!(queue.get(&imm_1.id).unwrap().attempts, 1);
    assert_eq!(
        queue.get(&ordinary_after.id).unwrap().status,
        TaskStatus::Queued,
        "ordinary lane must remain bounded across scheduler replacement"
    );

    block.release();

    let tasks = [&ordinary, &imm_1, &ordinary_after, &imm_2];
    wait_for_scheduler(
        &mut new,
        progress_check(&magi_home, &queue, &tasks, Duration::from_secs(90), awaiting_landing),
        "all tasks to finish cleanly after restart",
    )
    .await;

    for t in [&ordinary, &imm_1, &ordinary_after, &imm_2] {
        let saved = queue.get(&t.id).unwrap();
        assert_eq!(saved.attempts, 1);
        assert_eq!(saved.runs.len(), 1);
    }
}
}

#[test]
fn progress_check_detects_stall_despite_daemon_heartbeats_and_reports_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let queue = Queue::at(home.join("queue"));
    let mut task = Task::new(
        "ordinary".to_owned(),
        "create note.txt".to_owned(),
        home.to_path_buf(),
        Source::Human,
    );
    queue.put(&mut task).unwrap();
    let key = format!("task:{}", task.id);

    let tasks = [&task];
    let start = Instant::now();
    let mut check = progress_check_at(
        home,
        &queue,
        &tasks,
        Duration::from_millis(5),
        Duration::from_millis(60),
        start,
        |_, _| PollOutcome::Pending,
    );

    let mut poll_at = |ms| check(start + Duration::from_millis(ms));
    assert_eq!(poll_at(0), PollOutcome::Pending);

    // Durable interrupt/control transitions count as progress and reset the stall timer.
    std::fs::write(home.join("scheduler-interrupt.json"), r#"{"Parking":{}}"#).unwrap();
    assert_eq!(poll_at(40), PollOutcome::Pending);
    assert_eq!(poll_at(70), PollOutcome::Pending);

    magi::worker::request(home, &key, magi::worker::Control::Park).unwrap();
    assert_eq!(poll_at(80), PollOutcome::Pending);
    assert_eq!(poll_at(110), PollOutcome::Pending);

    // Pure daemon heartbeat updates (incrementing `polls`) must NOT mask a stall.
    let heartbeat = |poll| {
        std::fs::write(
            home.join("daemon.json"),
            format!(r#"{{"polls":{poll},"idle":false,"current":[]}}"#),
        )
        .unwrap();
    };
    heartbeat(1);
    assert_eq!(poll_at(135), PollOutcome::Pending);
    heartbeat(2);
    let PollOutcome::Failed(reason) = poll_at(140) else {
        panic!("stall should fail even when daemon.json polls keep advancing");
    };
    assert!(reason.contains("no scheduler progress"), "{reason}");
    assert!(reason.contains("interrupt="), "{reason}");
    assert!(reason.contains("Parking"), "{reason}");
    assert!(reason.contains("daemon=Some("), "{reason}");
    assert!(reason.contains("active_workers=["), "{reason}");
    assert!(reason.contains("control=Some(Park)"), "{reason}");
    assert!(reason.contains(&task.id), "{reason}");
}

#[test]
fn progress_check_detects_absolute_timeout_despite_interrupt_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let queue = Queue::at(home.join("queue"));
    let mut task = Task::new(
        "ordinary".to_owned(),
        "create note.txt".to_owned(),
        home.to_path_buf(),
        Source::Human,
    );
    queue.put(&mut task).unwrap();
    let tasks = [&task];
    let start = Instant::now();
    let mut check = progress_check_at(
        home,
        &queue,
        &tasks,
        Duration::from_millis(5),
        Duration::from_millis(60),
        start,
        |_, _| PollOutcome::Pending,
    );

    // Every sample observes progress, including the sample at the deadline.
    for ms in [0, 40, 80, 120, 160, 200, 239] {
        std::fs::write(home.join("scheduler-interrupt.json"), format!("{ms}")).unwrap();
        assert_eq!(
            check(start + Duration::from_millis(ms)),
            PollOutcome::Pending
        );
    }
    std::fs::write(home.join("scheduler-interrupt.json"), "240").unwrap();
    let PollOutcome::Failed(reason) = check(start + Duration::from_millis(240)) else {
        panic!("absolute timeout should fail despite continuous progress");
    };
    assert!(reason.contains("absolute limit of 240ms"), "{reason}");
    assert!(reason.contains("interrupt="), "{reason}");
    assert!(reason.contains("daemon="), "{reason}");
    assert!(reason.contains("active_workers=["), "{reason}");
    assert!(reason.contains(&task.id), "{reason}");
}
