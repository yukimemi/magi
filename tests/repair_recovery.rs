//! Owner authorization of a retained dirty repair snapshot
//! (`recover-repair`): exact binding, idempotent requests, and refusals that
//! write nothing.

use std::path::{Path, PathBuf};

use magi::{
    config::{Config, MergeMode},
    land_sync_recovery::{ObservedPr, PrObserver},
    queue::{Queue, Source, Task},
    repair_checkpoint::{Observed, observe},
    repair_checkpoint_control::{BeforeWrite, Request, receipt_path, recover_with},
    run::{MergeOutcome, PrRecord, RunState, RunStatus},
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
    _tmp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    queue: Queue,
    run: String,
    head: String,
}

impl Fixture {
    /// A blocked landing run whose dead driver left uncommitted changes.
    fn dirty() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let repo = home.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "fixture"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(repo.join("base"), "base").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["checkout", "-q", "-b", "winner"]);
        std::fs::write(repo.join("feature"), "impl").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "feat: impl"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);

        let mut config = Config::default();
        config.graph.land = true;
        config.graph.land_approval = true;
        let mut run = RunState::new(
            repo.clone(),
            "main".into(),
            base,
            "repair the landing".into(),
            config,
        );
        run.begin_pass();
        run.status = RunStatus::Blocked;
        run.driver_exited = true;
        run.candidates.push(
            serde_json::from_value(serde_json::json!({
                "index": 0, "label": "A", "agent": "fixture",
                "branch": "winner", "worktree": repo
            }))
            .unwrap(),
        );
        run.tally = Some(
            serde_json::from_value(serde_json::json!({
                "first_choice": {}, "borda": {}, "winner": "A",
                "unanimous_initial": true, "deliberated": false,
                "changed_votes": 0, "unanimous_final": true
            }))
            .unwrap(),
        );
        run.pr_pushed_head = Some(head.clone());
        run.pr = Some(PrRecord {
            url: PR_URL.into(),
            number: 42,
            state: "open".into(),
            checks: "red".into(),
            round: 1,
            rounds: 4,
            red_at_merge: Vec::new(),
        });
        run.merge = Some(MergeOutcome {
            mode: MergeMode::Pr,
            ok: true,
            detail: PR_URL.into(),
            empty: false,
        });
        run.event("land", "gave up: landing worktree is dirty");

        let queue = Queue::at(home.join("queue"));
        let mut task = Task::new(
            "landing".into(),
            run.instruction.clone(),
            repo.clone(),
            Source::Human,
        );
        task.link_run(&run.id);
        task.hold_machine(Some("landing worktree is dirty".into()));
        queue.put(&mut task).unwrap();
        run.origin = Some(magi::run::Origin::queue(&task.id));
        run.save_under(&home).unwrap();

        // The interrupted writer's leftovers.
        std::fs::write(repo.join("feature"), "repaired").unwrap();
        std::fs::write(repo.join("new.txt"), "new").unwrap();

        Self {
            run: run.id.clone(),
            _tmp: tmp,
            home,
            repo,
            queue,
            head,
        }
    }

    async fn tree(&self) -> String {
        match observe(&self.repo).await.unwrap() {
            Observed::Dirty(live) => live.tree,
            other => panic!("{other:?}"),
        }
    }

    fn observer(&self, head: &str) -> StaticObserver {
        StaticObserver(ObservedPr {
            url: PR_URL.into(),
            number: 42,
            open: true,
            head: head.into(),
            base_branch: Some("main".into()),
        })
    }

    fn request(&self, id: &str, tree: &str) -> Request {
        Request {
            run: self.run.clone(),
            head: self.head.clone(),
            tree: tree.into(),
            actor: "cli".into(),
            request: id.into(),
        }
    }

    fn state(&self) -> RunState {
        RunState::load_under(&self.run, &self.home).unwrap()
    }
}

#[tokio::test]
async fn an_owner_authorization_binds_the_exact_snapshot_and_queues_the_same_run() {
    let fx = Fixture::dirty();
    let tree = fx.tree().await;
    let outcome = recover_with(
        &fx.queue,
        &fx.home,
        fx.request("req-1", &tree),
        &fx.observer(&fx.head),
    )
    .await
    .unwrap();
    assert!(!outcome.repeated);
    let pin = outcome
        .task
        .resume_override
        .as_ref()
        .expect("pinned resume");
    assert_eq!(pin.pinned_run.as_deref(), Some(fx.run.as_str()));

    let state = fx.state();
    let auth = state.dirty_repair.pending_authorization().unwrap();
    assert_eq!(auth.request, "cli/req-1");
    assert_eq!(
        (auth.head.as_str(), auth.tree.as_str()),
        (fx.head.as_str(), tree.as_str())
    );
    assert_eq!(auth.pr_head, fx.head);
    assert!(
        state
            .events
            .last()
            .unwrap()
            .message
            .contains("owner authorized saving tree")
    );
    // Authorizing changes nothing in the worktree.
    assert_eq!(git(&fx.repo, &["rev-parse", "HEAD"]), fx.head);
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("feature")).unwrap(),
        "repaired"
    );

    // The same request again is reported, not granted twice.
    let again = recover_with(
        &fx.queue,
        &fx.home,
        fx.request("req-1", &tree),
        &fx.observer(&fx.head),
    )
    .await
    .unwrap();
    assert!(again.repeated);
    assert_eq!(fx.state().dirty_repair.authorizations.len(), 1);

    // The same id with other arguments is refused.
    let reused = recover_with(
        &fx.queue,
        &fx.home,
        fx.request("req-1", &"a".repeat(40)),
        &fx.observer(&fx.head),
    )
    .await
    .unwrap_err();
    assert!(reused.is::<BeforeWrite>(), "{reused:#}");
}

#[tokio::test]
async fn a_changed_snapshot_or_pr_head_refuses_before_writing() {
    let fx = Fixture::dirty();
    let tree = fx.tree().await;

    let stale = recover_with(
        &fx.queue,
        &fx.home,
        fx.request("stale", &"b".repeat(40)),
        &fx.observer(&fx.head),
    )
    .await
    .unwrap_err();
    assert!(stale.is::<BeforeWrite>(), "{stale:#}");
    assert!(format!("{stale:#}").contains("changed since the hold"));

    let moved = recover_with(
        &fx.queue,
        &fx.home,
        fx.request("moved", &tree),
        &fx.observer(&"c".repeat(40)),
    )
    .await
    .unwrap_err();
    assert!(moved.is::<BeforeWrite>(), "{moved:#}");

    assert!(fx.state().dirty_repair.authorizations.is_empty());
    assert!(!receipt_path(&fx.home, "cli", "stale").exists());
    assert!(!receipt_path(&fx.home, "cli", "moved").exists());
    let task = fx.queue.list().into_iter().next().unwrap();
    assert!(task.resume_override.is_none());

    // A worktree someone cleaned has nothing to authorize.
    git(&fx.repo, &["checkout", "--", "feature"]);
    std::fs::remove_file(fx.repo.join("new.txt")).unwrap();
    let clean = recover_with(
        &fx.queue,
        &fx.home,
        fx.request("clean", &tree),
        &fx.observer(&fx.head),
    )
    .await
    .unwrap_err();
    assert!(format!("{clean:#}").contains("no uncommitted changes"));
}
