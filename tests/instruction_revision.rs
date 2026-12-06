//! Owner-authorized adoption of a revised task instruction into a retained
//! run with an open pull request (`adopt-instruction`): admission, durable
//! idempotent receipts, replay after interruption, head binding, and the
//! normal fences that must stay shut.

use std::path::{Path, PathBuf};

use magi::{
    config::{Config, MergeMode},
    instruction_revision_control::{self, BeforeWrite, Request},
    land_sync_recovery::{ObservedPr, PrObserver},
    queue::{Queue, Source, Task},
    run::{GateRepairE2e, MergeOutcome, MergeRepairPhase, PrRecord, RunState, RunStatus},
};

fn git(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}

struct StaticObserver(ObservedPr);

impl PrObserver for StaticObserver {
    async fn observe_pr(&self, _repo: &Path, _pr_url: &str) -> anyhow::Result<ObservedPr> {
        Ok(self.0.clone())
    }
}

const PR_URL: &str = "https://github.com/example/repo/pull/42";

struct Fixture {
    tmp: tempfile::TempDir,
    repo: PathBuf,
    queue: Queue,
    run: RunState,
    head: String,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();

        let repo = home.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["config", "user.name", "fixture"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(repo.join("base"), "base").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);

        let origin = home.join("origin.git");
        git(&repo, &["init", "--bare", origin.to_str().unwrap()]);
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&repo, &["push", "origin", "main"]);

        git(&repo, &["checkout", "-b", "winner"]);
        std::fs::write(repo.join("feature"), "impl").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "feat: impl"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["push", "origin", "HEAD:refs/heads/task-head"]);

        // Advance origin/main ahead of winner.
        git(&repo, &["checkout", "main"]);
        std::fs::write(repo.join("upstream"), "upstream").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "upstream"]);
        git(&repo, &["push", "origin", "main"]);
        git(&repo, &["checkout", "winner"]);

        let mut config = Config::default();
        config.graph.land = true;
        config.graph.land_rounds = 4;
        config.graph.land_approval = true;

        let mut run = RunState::new(
            repo.clone(),
            "main".into(),
            base.clone(),
            "use teravars 0.7.0".into(),
            config,
        );
        run.begin_pass();
        run.status = RunStatus::Blocked;
        run.driver_exited = true;
        run.candidates.push(
            serde_json::from_value(serde_json::json!({
                "index": 0,
                "label": "A",
                "agent": "fixture",
                "branch": "winner",
                "worktree": repo
            }))
            .unwrap(),
        );
        run.tally = Some(
            serde_json::from_value(serde_json::json!({
                "first_choice": {},
                "borda": {},
                "winner": "A",
                "unanimous_initial": true,
                "deliberated": false,
                "changed_votes": 0,
                "unanimous_final": true
            }))
            .unwrap(),
        );
        run.reviews.push(
            serde_json::from_value(serde_json::json!({
                "round": 1,
                "head": head,
                "expected": 2,
                "answered": 2,
                "reviews": [],
                "clean": true,
                "e2e": [{"command": "cargo test", "code": 0, "output_tail": "ok", "duration_ms": 10}],
                "verified_head": head,
                "verified_at": jiff::Timestamp::now(),
                "e2e_deferred": false
            }))
            .unwrap(),
        );
        run.head_e2e = Some(GateRepairE2e::new(head.clone(), true, Vec::new()));
        run.gate_ran = true;
        run.gate_head = Some(head.clone());
        run.pr_head = Some("task-head".into());
        run.pr_pushed_head = Some(head.clone());
        run.pr = Some(PrRecord {
            url: PR_URL.to_owned(),
            number: 42,
            state: "open".to_owned(),
            checks: "green".to_owned(),
            round: 0,
            rounds: 4,
            red_at_merge: Vec::new(),
        });
        run.merge = Some(MergeOutcome {
            mode: MergeMode::Pr,
            ok: false,
            detail: "waiting for merge approval".into(),
            empty: false,
        });
        run.status = RunStatus::Landing;

        let queue = Queue::at(home.join("queue"));
        let mut task = Task::new(
            "dependency".into(),
            run.instruction.clone(),
            repo.clone(),
            Source::Human,
        );
        task.link_run(&run.id);
        task.hold_machine(Some("waiting".into()));
        queue.put(&mut task).unwrap();
        run.origin = Some(magi::run::Origin::queue(&task.id));
        run.save_under(&home).unwrap();

        Self {
            tmp,
            repo,
            queue,
            run,
            head,
        }
    }

    fn observer(&self) -> StaticObserver {
        StaticObserver(ObservedPr {
            url: PR_URL.to_owned(),
            number: 42,
            open: true,
            head: self.head.clone(),
            base_branch: Some("main".to_owned()),
        })
    }

    fn state(&self) -> RunState {
        RunState::load_under(&self.run.id, self.tmp.path()).unwrap()
    }

    /// What `magi task control retry` does: revise the held task's instruction.
    fn revise(&self, instruction: &str) -> Task {
        let id = self.queue.list().pop().unwrap().id;
        let _claim = self.queue.claim(&id).unwrap();
        let mut task = self.queue.get(&id).unwrap();
        task.edit(task.title.clone(), instruction.to_owned())
            .unwrap();
        self.queue.put(&mut task).unwrap();
        self.queue.get(&id).unwrap()
    }

    fn request(&self, id: &str) -> Request {
        Request {
            run: self.run.id.clone(),
            head: self.head.clone(),
            actor: "cli".into(),
            request: id.into(),
        }
    }
}

const REVISED: &str = "use teravars 0.8.0";

#[tokio::test]
async fn revised_instruction_is_adopted_into_the_same_run_and_pr_once() {
    let fx = Fixture::new();
    let home = fx.tmp.path();
    let task = fx.revise(REVISED);
    assert_eq!(task.instruction_rev, 1);
    let outcome = instruction_revision_control::adopt_with(
        &fx.queue,
        home,
        fx.request("rev-1"),
        &fx.observer(),
    )
    .await
    .unwrap();
    assert!(!outcome.repeated);
    assert_eq!(
        outcome.task.resume_override.as_ref().unwrap().pinned_run,
        Some(fx.run.id.clone())
    );
    assert_eq!(outcome.task.instruction_revision_requests, ["cli/rev-1"]);

    let run = fx.state();
    assert_eq!(run.instruction, REVISED);
    assert_eq!(run.task_instruction.as_deref(), Some(REVISED));
    assert_eq!(run.task_instruction_rev, Some(1));
    assert_eq!(run.pr.as_ref().unwrap().url, PR_URL, "same PR");
    assert_eq!(run.instruction_revisions.len(), 1);
    assert_eq!(
        run.instruction_revisions[0].previous_instruction,
        "use teravars 0.7.0"
    );
    // One bounded repair on the same run, from the exact head; nothing verified survives.
    assert_eq!(run.merge_repairs.len(), 1);
    assert_eq!(run.merge_repairs[0].phase, MergeRepairPhase::Requested);
    assert_eq!(run.merge_repairs[0].head, fx.head);
    assert_eq!(
        run.merge_repairs[0].gate_head.as_deref(),
        Some(fx.head.as_str())
    );
    assert!(!run.gate_ran && run.gate_head.is_none() && run.head_e2e.is_none());
    assert_eq!(run.verification_history.len(), 1);
    assert_eq!(
        run.reviews.len(),
        1,
        "history is kept for the repair request"
    );
    assert_eq!(run.status, RunStatus::Landing);

    // Replaying the same request neither adopts nor files a repair again.
    let again = instruction_revision_control::adopt_with(
        &fx.queue,
        home,
        fx.request("rev-1"),
        &fx.observer(),
    )
    .await
    .unwrap();
    assert!(again.repeated);
    let run = fx.state();
    assert_eq!(run.instruction_revisions.len(), 1);
    assert_eq!(run.merge_repairs.len(), 1);

    // The same id with other arguments is refused, and so is a second adoption
    // of a generation the run already holds.
    let mut other = fx.request("rev-1");
    other.head = "c".repeat(40);
    let err = instruction_revision_control::adopt_with(&fx.queue, home, other, &fx.observer())
        .await
        .unwrap_err();
    assert!(err.is::<BeforeWrite>(), "{err:#}");
    let err = instruction_revision_control::adopt_with(
        &fx.queue,
        home,
        fx.request("rev-2"),
        &fx.observer(),
    )
    .await
    .unwrap_err();
    assert!(err.is::<BeforeWrite>(), "{err:#}");
    assert!(err.to_string().contains("no newer instruction"), "{err:#}");
    assert_eq!(fx.state().merge_repairs.len(), 1);
}

#[tokio::test]
async fn unrevised_task_and_wrong_heads_are_refused_before_any_write() {
    let fx = Fixture::new();
    let home = fx.tmp.path();
    let observer = fx.observer();

    // No revision: the ordinary instruction fence stays shut.
    let err = instruction_revision_control::adopt_with(&fx.queue, home, fx.request("a"), &observer)
        .await
        .unwrap_err();
    assert!(
        err.is::<BeforeWrite>() && err.to_string().contains("no newer instruction"),
        "{err:#}"
    );

    fx.revise(REVISED);
    let mut wrong = fx.request("b");
    wrong.head = "a".repeat(40);
    let err = instruction_revision_control::adopt_with(&fx.queue, home, wrong, &observer)
        .await
        .unwrap_err();
    assert!(
        err.is::<BeforeWrite>() && err.to_string().contains("retained HEAD changed"),
        "{err:#}"
    );

    let stale_pr = StaticObserver(ObservedPr {
        head: "b".repeat(40),
        ..observer.0.clone()
    });
    let err = instruction_revision_control::adopt_with(&fx.queue, home, fx.request("c"), &stale_pr)
        .await
        .unwrap_err();
    assert!(
        err.is::<BeforeWrite>() && err.to_string().contains("published PR head"),
        "{err:#}"
    );

    // A public branch that moved on without this run is not adoptable.
    git(&fx.repo, &["commit", "--allow-empty", "-m", "external"]);
    git(&fx.repo, &["push", "origin", "HEAD:refs/heads/task-head"]);
    git(&fx.repo, &["reset", "--hard", &fx.head]);
    let err = instruction_revision_control::adopt_with(&fx.queue, home, fx.request("d"), &observer)
        .await
        .unwrap_err();
    assert!(
        err.is::<BeforeWrite>() && err.to_string().contains("public branch"),
        "{err:#}"
    );

    for id in ["a", "b", "c", "d"] {
        assert!(!instruction_revision_control::receipt_path(home, "cli", id).exists());
    }
    let run = fx.state();
    assert!(run.instruction_revisions.is_empty() && run.merge_repairs.is_empty());
    assert_eq!(run.instruction, "use teravars 0.7.0");
}

/// Interrupted acceptances: a prepared receipt with or without the run already
/// adopted completes from the saved record, with one repair and one budget.
#[tokio::test]
async fn interrupted_acceptance_resumes_without_a_second_adoption() {
    for run_saved in [false, true] {
        let fx = Fixture::new();
        let home = fx.tmp.path();
        let mut task = fx.revise(REVISED);
        task.release_operator("retry", None);
        fx.queue.put(&mut task).unwrap();
        let task = fx.queue.get(&task.id).unwrap();
        assert!(task.status.runnable());
        let mut queued = task.clone();
        queued.release_operator("instruction-revision", None);
        queued
            .instruction_revision_requests
            .push("cli/crash".into());
        let receipt = serde_json::json!({
            "request": fx.request("crash"),
            "phase": "prepared",
            "binding": {
                "task": task,
                "instruction": REVISED,
                "rev": task.instruction_rev,
                "head": fx.head,
                "pr": PR_URL,
                "repair": "instruction-cli-crash",
            },
            "queued": queued,
            "created_at": jiff::Timestamp::now(),
        });
        let path = instruction_revision_control::receipt_path(home, "cli", "crash");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        if run_saved {
            let mut run = fx.state();
            instruction_revision_control::adopt_into_run(
                &mut run,
                "cli/crash",
                "instruction-cli-crash",
                REVISED,
                task.instruction_rev,
                &fx.head,
                PR_URL,
            );
            run.save_under(home).unwrap();
            // The daemon must not claim (or stamp dispatch metadata on) a
            // released task between the run save and queue commit.
            assert!(fx.queue.claim(&task.id).is_err());
            assert_eq!(
                serde_json::to_value(fx.queue.get(&task.id).unwrap()).unwrap(),
                receipt["binding"]["task"]
            );
        }

        let outcome = instruction_revision_control::adopt_with(
            &fx.queue,
            home,
            fx.request("crash"),
            &fx.observer(),
        )
        .await
        .unwrap();
        assert!(
            outcome.reconciled && !outcome.repeated,
            "run_saved={run_saved}"
        );
        assert_eq!(outcome.task.instruction_revision_requests, ["cli/crash"]);
        assert!(fx.queue.claim(&task.id).is_ok());
        let run = fx.state();
        assert_eq!(run.instruction_revisions.len(), 1, "run_saved={run_saved}");
        assert_eq!(run.merge_repairs.len(), 1, "run_saved={run_saved}");
        assert_eq!(run.instruction, REVISED);
        assert!(
            instruction_revision_control::adopt_with(
                &fx.queue,
                home,
                fx.request("crash"),
                &fx.observer()
            )
            .await
            .unwrap()
            .repeated
        );
    }
}

#[tokio::test]
async fn ownership_checks_report_specific_diagnostic_per_condition() {
    use magi::pr_recovery::Selection;
    use magi::queue::TaskStatus;

    let fx = Fixture::new();
    let home = fx.tmp.path();
    let observer = fx.observer();
    let task_id = fx.revise(REVISED).id;

    // Running status
    {
        let mut t = fx.queue.get(&task_id).unwrap();
        t.status = TaskStatus::Running;
        fx.queue.put(&mut t).unwrap();
        let err = instruction_revision_control::adopt_with(
            &fx.queue,
            home,
            fx.request("ir-run"),
            &observer,
        )
        .await
        .unwrap_err();
        assert!(err.is::<BeforeWrite>(), "{err:#}");
        assert!(err.to_string().contains("currently running"), "{err:#}");
    }

    // Done status
    {
        let mut t = fx.queue.get(&task_id).unwrap();
        t.status = TaskStatus::Done;
        fx.queue.put(&mut t).unwrap();
        let err = instruction_revision_control::adopt_with(
            &fx.queue,
            home,
            fx.request("ir-done"),
            &observer,
        )
        .await
        .unwrap_err();
        assert!(err.is::<BeforeWrite>(), "{err:#}");
        assert!(err.to_string().contains("already done"), "{err:#}");
    }

    // fresh_start
    {
        let mut t = fx.queue.get(&task_id).unwrap();
        t.status = TaskStatus::Held;
        t.fresh_start = true;
        fx.queue.put(&mut t).unwrap();
        let err = instruction_revision_control::adopt_with(
            &fx.queue,
            home,
            fx.request("ir-fresh"),
            &observer,
        )
        .await
        .unwrap_err();
        assert!(err.is::<BeforeWrite>(), "{err:#}");
        assert!(err.to_string().contains("fresh_start"), "{err:#}");
    }

    // review_branch (instruction adoption never accepts a saved review_branch)
    {
        let mut t = fx.queue.get(&task_id).unwrap();
        t.fresh_start = false;
        t.review_branch = Some("magi/e6c5/A".into());
        fx.queue.put(&mut t).unwrap();
        let err = instruction_revision_control::adopt_with(
            &fx.queue,
            home,
            fx.request("ir-review"),
            &observer,
        )
        .await
        .unwrap_err();
        assert!(err.is::<BeforeWrite>(), "{err:#}");
        assert!(
            err.to_string().contains("review_branch (magi/e6c5/A)"),
            "{err:#}"
        );
    }

    // pr_recovery
    {
        let mut t = fx.queue.get(&task_id).unwrap();
        t.review_branch = None;
        t.pr_recovery = Some(Selection {
            url: PR_URL.into(),
            branch: "task-head".into(),
            head: fx.head.clone(),
            source_head: None,
            source_run: None,
            source_proof: None,
            disposition: None,
            instruction: t.instruction.clone(),
            approved_at: jiff::Timestamp::now(),
        });
        fx.queue.put(&mut t).unwrap();
        let err = instruction_revision_control::adopt_with(
            &fx.queue,
            home,
            fx.request("ir-pr-rec"),
            &observer,
        )
        .await
        .unwrap_err();
        assert!(err.is::<BeforeWrite>(), "{err:#}");
        let msg = err.to_string();
        assert!(msg.contains("pr_recovery"), "{msg}");
        assert!(msg.contains(PR_URL), "{msg}");
    }

    // Interrupted replay after run adoption (`adopted == true`) still reports specific status errors.
    for (status, expected, req_id) in [
        (TaskStatus::Running, "currently running", "ir-replay-run"),
        (TaskStatus::Done, "already done", "ir-replay-done"),
    ] {
        let fx = Fixture::new();
        let home = fx.tmp.path();
        let mut task = fx.revise(REVISED);
        task.status = status;
        fx.queue.put(&mut task).unwrap();
        let task = fx.queue.get(&task.id).unwrap();
        let mut queued = task.clone();
        queued.release_operator("instruction-revision", None);
        queued
            .instruction_revision_requests
            .push(format!("cli/{req_id}"));
        let receipt = serde_json::json!({
            "request": fx.request(req_id),
            "phase": "authorized",
            "binding": {
                "task": task,
                "instruction": REVISED,
                "rev": task.instruction_rev,
                "head": fx.head,
                "pr": PR_URL,
                "repair": format!("instruction-cli-{req_id}"),
            },
            "queued": queued,
            "created_at": jiff::Timestamp::now(),
        });
        let path = instruction_revision_control::receipt_path(home, "cli", req_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let mut run = fx.state();
        instruction_revision_control::adopt_into_run(
            &mut run,
            &format!("cli/{req_id}"),
            &format!("instruction-cli-{req_id}"),
            REVISED,
            task.instruction_rev,
            &fx.head,
            PR_URL,
        );
        run.save_under(home).unwrap();

        let err = instruction_revision_control::adopt_with(
            &fx.queue,
            home,
            fx.request(req_id),
            &fx.observer(),
        )
        .await
        .unwrap_err();
        assert!(
            !err.is::<BeforeWrite>(),
            "replay error must not be BeforeWrite: {err:#}"
        );
        assert!(err.to_string().contains(expected), "{err:#}");
    }
}
