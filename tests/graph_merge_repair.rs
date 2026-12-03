//! Repair a held PR in place, retaining evidence and requiring a new decision.
#![cfg(unix)]
mod common;

use magi::config::MergeMode;
use magi::{
    ask::Questions,
    graph::Runner,
    land::{APPROVAL_NODE, REPAIR},
    run::{MergeOutcome, MergeRepairPhase, Origin, RunState, RunStatus},
};
use std::{os::unix::fs::PermissionsExt, path::Path};

fn forge(dir: &Path, branch: &str) {
    let bin = dir.join("forge");
    std::fs::create_dir_all(&bin).unwrap();
    let script = bin.join("gh");
    std::fs::write(&script, r#"#!/bin/sh
printf '%s\n' "$*" >> "$REPAIR_FORGE/calls"
pr_state=OPEN
if test -f "$REPAIR_FORGE/closed"; then pr_state=CLOSED; fi
sha=$(git ls-remote --refs origin "refs/heads/$REPAIR_BRANCH" 2>/dev/null | cut -f1)
if test -f "$REPAIR_FORGE/head"; then sha=$(cat "$REPAIR_FORGE/head"); fi
case "$1 $2" in
 'pr view') printf '{"url":"https://github.com/example/repo/pull/42","number":42,"state":"%s","title":"feat: existing work","reviews":[],"comments":[],"mergeStateStatus":"CLEAN","headRefOid":"%s","baseRefName":"main","autoMergeRequest":null,"headRefName":"%s","isCrossRepository":false}\n' "$pr_state" "$sha" "$REPAIR_BRANCH" ;;
 'api graphql') printf '{"data":{"repository":{"pullRequest":{"commits":{"nodes":[{"commit":{"oid":"%s","statusCheckRollup":{"contexts":{"pageInfo":{"hasNextPage":false},"nodes":[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}]}}}}]}}}}}\n' "$sha" ;;
 'api repos/{owner}/{repo}/pulls/42/comments') echo '[]' ;;
 'pr merge') case "$*" in *--disable-auto*)
   if test -f "$REPAIR_FORGE/late-answer"; then
     rm "$REPAIR_FORGE/late-answer"
     (unset MAGI_RUN MAGI_NODE MAGI_SEAT; cd "$REPAIR_HOME" || exit; "$REPAIR_CLI" answer "$REPAIR_LATE_QUESTION" --reply "$REPAIR_LATE_CHOICE") > "$REPAIR_FORGE/late-answer-result" 2>&1 || exit 97
   fi
   exit 0 ;; *) exit 99 ;; esac ;;
 'pr comment') exit 0 ;;
 'pr close') test ! -f "$REPAIR_FORGE/refuse-close" || exit 7; touch "$REPAIR_FORGE/closed" ;;
 *) exit 98 ;;
esac
"#).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![bin.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let cli_env = common::magi_cli_env(&magi::run::home(), "REPAIR_CLI");
    // SAFETY: each e2e test runs in an isolated child, before its driver starts.
    unsafe {
        std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
        std::env::set_var("REPAIR_FORGE", &bin);
        std::env::set_var("REPAIR_BRANCH", branch);
        // These defaults configure the embedded library process, not a CLI
        // child. Keep its explicit worker executable and embedding identity.
        for (key, value) in cli_env {
            std::env::set_var(key, value);
        }
        std::env::set_var("REPAIR_HOME", magi::run::home());
    }
    let agent = dir.join("mock-agent.sh");
    let original = std::fs::read_to_string(&agent).unwrap();
    let prefix = r#"#!/bin/sh
if grep -q 'Land round' "$MAGI_PROMPT_FILE"; then
  cp "$MAGI_PROMPT_FILE" "$REPAIR_FORGE/evidence"
  echo fix >> "$REPAIR_FORGE/fixes"
  if test ! -f "$REPAIR_FORGE/noop"; then
    echo repaired >> repaired.txt
    git add repaired.txt
    git commit -q -m 'fix: repair held findings'
  fi
  echo 'repair turn completed'
  exit 0
fi
"#;
    std::fs::write(agent, format!("{prefix}\n{original}")).unwrap();
}

async fn held_pr(noop: bool, keep_findings: bool) -> (common::Fixture, Runner, String) {
    held_pr_choice(noop, keep_findings, REPAIR).await
}

async fn held_pr_choice(
    noop: bool,
    keep_findings: bool,
    choice: &str,
) -> (common::Fixture, Runner, String) {
    let home = common::home_lock().await;
    let mut fx = common::fixture_that_never_clears(home, 1);
    // These scenes exercise decisions, not host disk admission or cleanup.
    fx.config.disk.min_free_bytes = 0;
    fx.config.disk.auto_fold = false;
    let mut runner = Runner::start(
        &fx.repo,
        "create note.txt".into(),
        fx.config.clone(),
        Origin::operator(),
    )
    .await
    .unwrap();
    runner.execute().await.unwrap();
    assert_eq!(
        runner.state.status,
        RunStatus::Ready,
        "{:?}",
        runner.state.events
    );
    let w = runner.state.winner().unwrap().clone();
    let push = magi::git::push(&w.worktree, "origin", &w.branch)
        .await
        .unwrap();
    assert!(push.ok());
    forge(fx.tmp.path(), &w.branch);
    if noop {
        std::fs::write(fx.tmp.path().join("forge/noop"), "").unwrap();
    }
    runner.state.config.graph.land_approval = false;
    runner.state.config.merge.mode = MergeMode::Pr;
    if !keep_findings {
        for a in &mut runner.state.config.agents {
            a.env.remove("MOCK_ALWAYS_FINDING");
        }
    }
    runner.state.merge = Some(MergeOutcome {
        mode: MergeMode::Pr,
        ok: true,
        detail: "https://github.com/example/repo/pull/42".into(),
        empty: false,
    });
    runner.state.status = RunStatus::Landing;
    runner.state.save().unwrap();
    runner = Runner::resume(&runner.state.id).unwrap();
    runner.execute().await.unwrap();
    assert!(
        runner.state.parked,
        "events: {:?}; calls: {}",
        runner.state.events,
        std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap()
    );
    let id = runner
        .state
        .land_approval
        .as_ref()
        .unwrap()
        .question
        .clone();
    // Persist the exact legacy card shape, rather than manufacturing a
    // third button in memory. The real answer binary must migrate it.
    Questions::open()
        .update(&id, |q| {
            q.choices = vec!["merge".into(), "hold".into()];
            q.actions.clear();
            Ok(())
        })
        .unwrap();
    assert!(
        Questions::open()
            .get(&id)
            .unwrap()
            .choices
            .iter()
            .any(|c| c == REPAIR)
    );
    let answer = common::magi_cli(&magi::run::home())
        .args(["answer", &id, "--reply", choice])
        .env_remove("MAGI_RUN")
        .env_remove("MAGI_NODE")
        .output()
        .unwrap();
    assert!(
        answer.status.success(),
        "{}",
        String::from_utf8_lossy(&answer.stderr)
    );
    let acknowledgement = String::from_utf8(answer.stdout).unwrap();
    if choice == REPAIR {
        assert!(acknowledgement.contains("this answer command has not started repair"));
        assert!(acknowledgement.contains("Without one"));
        assert!(acknowledgement.contains(&format!("magi run --resume {}", runner.state.id)));
    }
    assert!(
        !fx.tmp.path().join("forge/fixes").exists(),
        "no daemon or driver is running in this scenario"
    );
    assert_eq!(
        Questions::open().get(&id).unwrap().resolution().as_deref(),
        Some(choice)
    );
    let duplicate = common::magi_cli(&magi::run::home())
        .args(["answer", &id, "--reply", choice])
        .env_remove("MAGI_RUN")
        .env_remove("MAGI_NODE")
        .output()
        .unwrap();
    assert!(!duplicate.status.success());
    (fx, runner, id)
}

async fn assert_fresh_decision(noop: bool) {
    let (fx, runner, old_question) = held_pr(noop, false).await;
    let id = runner.state.id.clone();
    let old_head = runner.state.land_approval.as_ref().unwrap().head.clone();
    let mut resumed = Runner::resume(&id).unwrap();
    resumed.execute().await.unwrap();
    assert_eq!(resumed.state.id, id);
    assert_eq!(
        resumed.state.status,
        RunStatus::Landing,
        "{:?}",
        resumed.state.events
    );
    assert!(resumed.state.parked);
    assert_eq!(
        resumed.state.merge_repairs[0].phase,
        MergeRepairPhase::Complete
    );
    assert_eq!(resumed.state.merge_repairs[0].question, old_question);
    assert!(
        !resumed.state.merge_repairs[0].reviews[0].reviews[0]
            .findings
            .is_empty()
    );
    assert!(resumed.state.reviews[0].clean);
    assert!(resumed.state.gate_status().ok());
    let next = resumed.state.land_approval.as_ref().unwrap();
    assert_ne!(next.question, old_question);
    assert_eq!(next.head == old_head, noop);
    assert!(Questions::open().get(&next.question).unwrap().status.open());
    assert_eq!(resumed.state.pr.as_ref().unwrap().number, 42);
    let evidence = std::fs::read_to_string(fx.tmp.path().join("forge/evidence")).unwrap();
    assert!(evidence.contains("R1-1-1"));
    assert!(evidence.contains("create fixed.txt"));
    assert!(evidence.contains("mock review"));
    assert_eq!(
        std::fs::read_to_string(fx.tmp.path().join("forge/fixes"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(
        calls
            .lines()
            .filter(|l| l.starts_with("pr merge"))
            .all(|l| l.contains("--disable-auto"))
    );
    // Re-enter the new unanswered decision: no second repair or task/run.
    let mut again = Runner::resume(&id).unwrap();
    again.execute().await.unwrap();
    assert_eq!(again.state.merge_repairs.len(), 1);
    assert_eq!(
        again.state.land_approval.as_ref().unwrap().question,
        next.question
    );
    assert_eq!(
        std::fs::read_to_string(fx.tmp.path().join("forge/fixes"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

common::e2e! {
async fn merge_repair_legacy_chat_refreshes_choices_on_the_next_turn() {
    let (fx, runner, id) = held_pr(false, false).await;
    let questions = Questions::open();
    questions.update(&id, |q| {
        q.status = magi::ask::QuestionStatus::Open;
        q.answer = None;
        q.choices = vec!["merge".into(), "hold".into()];
        q.actions.clear();
        Ok(())
    }).unwrap();
    let talks = magi::talk::Talks::open();
    let mut cfg = fx.config.clone();
    cfg.agents[0].command = vec!["sh".into(), "-c".into(), "cat".into()];
    cfg.agents[0].env.clear();
    cfg.talk.allow_write = false;
    let mut talk = magi::talk::begin(&talks, &cfg, fx.repo.clone(), Some(&cfg.agents[0].id)).unwrap();
    magi::talk::say(&talks.claim_turn(&talk.id).unwrap().unwrap(), &mut talk, &talks, &cfg, "Discuss the decision", Vec::new()).await.unwrap();
    let legacy = questions.update(&id, |q| {
        q.choices = vec!["merge".into(), "hold".into()];
        q.actions.clear();
        Ok(())
    }).unwrap().0;
    assert!(magi::consult::begin(&questions, &talks, &legacy, &talk).unwrap());
    talk = talks.get(&talk.id).unwrap();
    assert!(!talk.pending.contains("--reply 'fix findings and re-review'"));
    magi::talk::say(&talks.claim_turn(&talk.id).unwrap().unwrap(), &mut talk, &talks, &cfg, "What actions are available?", Vec::new()).await.unwrap();
    assert!(talk.turns.last().unwrap().body.contains("--reply 'fix findings and re-review'"));
    assert!(questions.get(&id).unwrap().status.open());
    assert!(RunState::load(&runner.state.id).unwrap().merge_repairs.is_empty());
    assert!(!fx.tmp.path().join("forge/fixes").exists());
}
}

common::e2e! {
async fn merge_repair_legacy_cli_answer_dispatches_through_parked_task_owner() {
    let (fx, mut runner, old_question) = held_pr(false, false).await;
    let queue = magi::queue::Queue::open();
    let mut task = magi::queue::Task::new("Existing PR".into(), runner.state.instruction.clone(), fx.repo.clone(), magi::queue::Source::Human);
    task.status = magi::queue::TaskStatus::Parked;
    task.runs.push(runner.state.id.clone());
    runner.state.origin = Some(Origin::queue(&task.id));
    runner.state.save().unwrap();
    queue.put(&mut task).unwrap();
    // Recreate an unanswered legacy card, then hold its parked owner before
    // the operator selects repair through the real CLI.
    Questions::open().update(&old_question, |q| {
        q.status = magi::ask::QuestionStatus::Open;
        q.answer = None;
        q.answered_at = None;
        q.choices = vec!["merge".into(), "hold".into()];
        q.actions.clear();
        Ok(())
    }).unwrap();
    task.hold_manual(Some("Pause this PR".into()));
    queue.put(&mut task).unwrap();
    let answer = common::magi_cli(&magi::run::home())
        .args(["answer", &old_question, "--reply", REPAIR])
        .env_remove("MAGI_RUN").env_remove("MAGI_NODE")
        .output().unwrap();
    assert!(answer.status.success(), "{}", String::from_utf8_lossy(&answer.stderr));
    let config = fx.tmp.path().join("dispatch.toml");
    let mut cfg = runner.state.config.clone();
    cfg.disk.min_free_bytes = 0;
    cfg.disk.auto_fold = false;
    std::fs::write(&config, toml::to_string(&cfg).unwrap()).unwrap();
    magi::daemon::serve_until(magi::daemon::Opts {
        repo: fx.repo.clone(), config: Some(config), once: true,
        worktrees_root: Some(fx.tmp.path().join("worktrees")),
        ..Default::default()
    }, magi::daemon::Stop::new()).await.unwrap();
    let disk = RunState::load(&runner.state.id).unwrap();
    assert_eq!(disk.merge_repairs.len(), 1);
    assert_eq!(disk.merge_repairs[0].question, old_question);
    assert_eq!(disk.merge_repairs[0].phase, MergeRepairPhase::Complete);
    assert!(disk.instruction.starts_with(&runner.state.instruction));
    assert!(disk.parked);
    assert_ne!(disk.land_approval.as_ref().unwrap().question, old_question);
    assert!(disk.gate_status().ok());
    assert_eq!(queue.list().len(), 1);
    let owner = queue.get(&task.id).unwrap();
    assert!(owner.runs.iter().all(|id| id == &disk.id));
    assert_eq!(owner.instruction, task.instruction);
    assert!(owner.action_applied(&old_question));
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(calls.lines().filter(|l| l.starts_with("pr merge")).all(|l| l.contains("--disable-auto")));
}
}

common::e2e! {
async fn merge_repair_keeps_the_pr_and_run_and_requires_fresh_approval() {
    assert_fresh_decision(false).await;
}
}

common::e2e! {
async fn merge_repair_no_change_still_reviews_and_requires_fresh_approval() {
    assert_fresh_decision(true).await;
}
}

common::e2e! {
async fn merge_repair_exhausted_again_presents_new_findings_without_merging() {
    let (_fx, runner, old_question) = held_pr(false, true).await;
    let mut resumed = Runner::resume(&runner.state.id).unwrap();
    resumed.execute().await.unwrap();
    assert!(resumed.state.parked, "{:?}", resumed.state.events);
    assert_eq!(resumed.state.merge_repairs[0].phase, MergeRepairPhase::Complete);
    assert!(!resumed.state.reviews[0].clean);
    let next = resumed.state.land_approval.as_ref().unwrap();
    assert_ne!(next.question, old_question);
    assert!(Questions::open().get(&next.question).unwrap().choices.iter().any(|c| c == REPAIR));
    assert_eq!(resumed.state.status, RunStatus::Landing);
}
}

common::e2e! {
async fn merge_repair_dirty_worktree_holds_with_recovery_guidance_without_dispatching_fixer() {
    let (fx, runner, _) = held_pr(false, false).await;
    std::fs::write(runner.state.winner().unwrap().worktree.join("dirty.txt"), "owner work").unwrap();
    let mut resumed = Runner::resume(&runner.state.id).unwrap();
    resumed.execute().await.unwrap();
    assert_eq!(resumed.state.status, RunStatus::Blocked);
    let disk = RunState::load(&resumed.state.id).unwrap();
    assert_eq!(disk.merge_repairs[0].phase, MergeRepairPhase::Failed);
    assert!(disk.merge_repairs[0].failure.as_ref().unwrap().contains("dirty"));
    assert!(!fx.tmp.path().join("forge/fixes").exists());
    assert!(disk.land_approval.is_none());
    assert_eq!(Questions::open().list().iter().filter(|q| q.run == disk.id && q.node == APPROVAL_NODE && q.status.open()).count(), 0);
}
}

async fn failed_contested_owner() -> (common::Fixture, Runner, magi::repair_budget::Request) {
    use magi::repair_budget::{Kind, Request};
    let (fx, runner, _) = held_pr(false, false).await;
    let winner = runner.state.winner().unwrap().clone();
    std::fs::write(winner.worktree.join("retained.txt"), "owner work").unwrap();
    let mut failed = Runner::resume(&runner.state.id).unwrap();
    failed.execute().await.unwrap();
    assert_eq!(
        failed.state.merge_repairs[0].phase,
        MergeRepairPhase::Failed
    );
    assert_eq!(failed.state.status, RunStatus::Blocked);
    magi::git::commit_all(&winner.worktree, "retain owner work")
        .await
        .unwrap();
    let head = magi::git::rev_parse(&winner.worktree, "HEAD")
        .await
        .unwrap();
    assert_ne!(head, failed.state.reviews.last().unwrap().head);
    assert_ne!(Some(&head), failed.state.pr_pushed_head.as_ref());
    failed.state.pr_head = Some(winner.branch);
    failed.state.config.verify.e2e = vec!["test -f fixed.txt".into()];
    failed.state.config.verify.gate = vec!["test -f fixed.txt".into()];
    let task = decision_owner(&mut failed, &fx).await;
    let request = Request {
        task: task.id,
        run: failed.state.id.clone(),
        kind: Kind::MergeRepair,
        rounds: 1,
        head,
        expect_pass: failed.state.passes.last().unwrap().index,
        request: "recover-1".into(),
        reason: "inspect retained failure".into(),
        tip: None,
        instruction: None,
        replace_request: None,
        evidence_digest: None,
        reopen_occurrence: None,
        confirm_legacy_reopen_hold: None,
    };
    (fx, failed, request)
}

common::e2e! {
async fn contested_grant_replaces_stale_unimported_receipt_and_requires_new_approval() {
    use magi::{queue::Queue, repair_budget::{grant, Phase}};
    let (fx, failed, mut request) = failed_contested_owner().await;
    let queue = Queue::open();
    let home = magi::run::home();
    let receipt = grant(&queue, &home, request.clone()).await.unwrap();
    assert_eq!(grant(&queue, &home, request.clone()).await.unwrap(), receipt);
    // The accepted receipt cannot authorize a closed PR.
    std::fs::write(fx.tmp.path().join("forge/closed"), "").unwrap();
    let mut stale = Runner::resume(&request.run).unwrap();
    assert!(stale.execute().await.is_err());
    assert!(RunState::load(&request.run).unwrap().repair_grants.is_empty());
    std::fs::remove_file(fx.tmp.path().join("forge/closed")).unwrap();
    // Unreadable evidence and a moved PR head cannot consume the accepted request.
    let original = Questions::open().path_of(&failed.state.merge_repairs[0].question);
    let original_bytes = std::fs::read(&original).unwrap();
    std::fs::write(&original, "{").unwrap();
    let mut stale = Runner::resume(&request.run).unwrap();
    assert!(stale.execute().await.is_err());
    assert!(RunState::load(&request.run).unwrap().repair_grants.is_empty());
    std::fs::write(&original, original_bytes).unwrap();
    let forge_head = fx.tmp.path().join("forge/head");
    std::fs::write(&forge_head, &request.head).unwrap();
    let mut stale = Runner::resume(&request.run).unwrap();
    assert!(stale.execute().await.is_err());
    assert!(RunState::load(&request.run).unwrap().repair_grants.is_empty());
    std::fs::remove_file(forge_head).unwrap();
    let wt = &failed.state.winner().unwrap().worktree;
    std::fs::write(wt.join("newer.txt"), "new retained work").unwrap();
    magi::git::commit_all(wt, "retain newer work").await.unwrap();
    let mut stale = Runner::resume(&request.run).unwrap();
    assert!(stale.execute().await.is_err());
    assert!(RunState::load(&request.run).unwrap().repair_grants.is_empty());
    request.replace_request = Some(request.request.clone());
    request.request = "recover-2".into();
    request.head = magi::git::rev_parse(wt, "HEAD").await.unwrap();
    let replacement = grant(&queue, &home, request.clone()).await.unwrap();
    let historical = failed.state.dir().join("artifacts/fix-1.prompt.md");
    std::fs::create_dir_all(historical.parent().unwrap()).unwrap();
    std::fs::write(&historical, "historical prompt").unwrap();
    let mut resumed = Runner::resume(&request.run).unwrap();
    resumed.execute().await.unwrap();
    let state = &resumed.state;
    assert_eq!(state.repair_grants.len(), 1);
    assert_eq!(state.repair_grants[0].receipt, replacement);
    assert_eq!(state.repair_grants[0].spent, 1);
    assert_eq!(state.repair_grants[0].phase, Phase::Complete);
    assert!(state.repair_grants[0].succeeded, "{:?}", state.events);
    assert_eq!(state.merge_repairs[0].phase, MergeRepairPhase::Failed);
    let head = magi::git::rev_parse(wt, "HEAD").await.unwrap();
    let review = state.reviews.last().unwrap();
    assert!(review.clean);
    assert_eq!(review.head, head);
    assert_eq!(review.verified_head.as_ref(), Some(&head));
    assert_eq!(review.e2e_status(), magi::run::E2eStatus::Passed);
    assert_eq!(state.gate_head.as_ref(), Some(&head));
    assert!(state.gate_status().ok());
    assert_eq!(state.pr_pushed_head.as_ref(), Some(&head));
    assert!(state.dir().join("artifacts/merge-recovery-1/fix-1.prompt.md").is_file());
    assert_eq!(state.pr.as_ref().unwrap().number, 42);
    assert_ne!(state.land_approval.as_ref().unwrap().question, failed.state.merge_repairs[0].question);
    assert!(state.parked);
    assert_eq!(std::fs::read_to_string(historical).unwrap(), "historical prompt");
    assert_eq!(grant(&queue, &home, request).await.unwrap(), replacement);
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(!calls.lines().any(|l| l.starts_with("pr merge") && !l.contains("--disable-auto")));
}
}

common::e2e! {
async fn contested_grant_reservation_survives_interruption() {
    use magi::{queue::Queue, repair_budget::{grant, Applied, Phase}};
    let (_fx, mut failed, request) = failed_contested_owner().await;
    let receipt = grant(&Queue::open(), &magi::run::home(), request.clone()).await.unwrap();
    let wt = failed.state.winner().unwrap().worktree.clone();
    failed.state.repair_grants.push(Applied {
        receipt, spent: 1, phase: Phase::Fixing, review_start: failed.state.reviews.len(),
        head: request.head.clone(), succeeded: false, conflict: None,
    });
    std::fs::write(wt.join("fixed.txt"), "retained interrupted fix").unwrap();
    failed.state.save().unwrap();
    let mut resumed = Runner::resume(&request.run).unwrap();
    resumed.execute().await.unwrap();
    assert!(resumed.state.repair_grants[0].succeeded, "{:?}", resumed.state.events);
    assert_eq!(resumed.state.repair_grants[0].spent, 1);
    assert_eq!(std::fs::read_to_string(wt.join("fixed.txt")).unwrap(), "retained interrupted fix");
    assert!(resumed.state.parked);
    assert!(!resumed.state.dir().join("artifacts/merge-recovery-1/fix-1.prompt.md").exists());
}
}

common::e2e! {
async fn contested_grant_refuses_new_owner_hold_after_acceptance() {
    use magi::{queue::Queue, repair_budget::grant};
    let (_fx, _failed, request) = failed_contested_owner().await;
    let queue = Queue::open();
    grant(&queue, &magi::run::home(), request.clone()).await.unwrap();
    let mut task = queue.get(&request.task).unwrap();
    task.hold_manual(Some("new owner hold".into()));
    queue.put(&mut task).unwrap();
    let mut resumed = Runner::resume(&request.run).unwrap();
    assert!(resumed.execute().await.is_err());
    assert!(RunState::load(&request.run).unwrap().repair_grants.is_empty());
}
}

common::e2e! {
async fn merge_repair_obsolete_head_answer_is_not_consumed() {
    let (fx, runner, old_question) = held_pr(false, false).await;
    let winner = runner.state.winner().unwrap();
    magi::git::git(&winner.worktree, &["commit", "--allow-empty", "-m", "fix: newer head"]).await.unwrap();
    let updated = magi::git::rev_parse(&winner.worktree, "HEAD").await.unwrap();
    assert!(magi::git::push(&winner.worktree, "origin", &winner.branch).await.unwrap().ok());
    let mut resumed = Runner::resume(&runner.state.id).unwrap();
    resumed.execute().await.unwrap();
    assert!(resumed.state.parked);
    assert!(resumed.state.merge_repairs.is_empty());
    assert_ne!(resumed.state.land_approval.as_ref().unwrap().question, old_question);
    assert_eq!(resumed.state.land_approval.as_ref().unwrap().head, updated);
    assert_eq!(resumed.state.gate_head.as_ref(), Some(&updated));
    assert_eq!(resumed.state.pr_pushed_head.as_ref(), Some(&updated));
    assert!(!fx.tmp.path().join("forge/fixes").exists());
}
}

common::e2e! {
async fn merge_repair_interruption_rolls_back_commits_and_untracked_edits_without_retry() {
    let (fx, mut runner, question) = held_pr(false, false).await;
    let head = runner.state.land_approval.as_ref().unwrap().head.clone();
    runner.state.merge_repairs.push(magi::run::MergeRepair {
        question, head: head.clone(), pr: "https://github.com/example/repo/pull/42".into(),
        reviews: runner.state.reviews.clone(), gate: runner.state.gate.clone(),
        gate_head: runner.state.gate_head.clone(), gate_fixes: Vec::new(), pre_gate: Vec::new(),
        phase: MergeRepairPhase::Fixing, failure: None,
    });
    runner.state.land_approval = None;
    runner.state.save().unwrap();
    let wt = &runner.state.winner().unwrap().worktree;
    std::fs::write(wt.join("partial.txt"), "unfinished repair").unwrap();
    magi::git::git(wt, &["add", "partial.txt"]).await.unwrap();
    magi::git::git(wt, &["commit", "-m", "fix: partial repair"]).await.unwrap();
    std::fs::write(wt.join("untracked.txt"), "unfinished edit").unwrap();
    let mut resumed = Runner::resume(&runner.state.id).unwrap();
    resumed.execute().await.unwrap();
    assert_eq!(magi::git::rev_parse(wt, "HEAD").await.unwrap(), head);
    assert!(magi::git::is_clean(wt).await.unwrap());
    assert!(!wt.join("partial.txt").exists() && !wt.join("untracked.txt").exists());
    assert_eq!(resumed.state.status, RunStatus::Blocked);
    assert_eq!(resumed.state.merge_repairs[0].phase, MergeRepairPhase::Failed);
    assert!(resumed.state.merge_repairs[0].failure.as_ref().unwrap().contains("rolled back"));
    assert!(resumed.state.land_approval.is_none());
    assert!(!fx.tmp.path().join("forge/fixes").exists());
}
}

common::e2e! {
async fn merge_repair_commit_storage_failure_holds_without_review_or_push() {
    let (fx, runner, _) = held_pr(false, false).await;
    let agent = fx.tmp.path().join("mock-agent.sh");
    let script = std::fs::read_to_string(&agent).unwrap();
    std::fs::write(agent, script.replace("echo repaired >> repaired.txt", "touch \"$(git rev-parse --git-path index.lock)\"\necho repaired >> repaired.txt")).unwrap();
    let mut resumed = Runner::resume(&runner.state.id).unwrap();
    resumed.execute().await.unwrap();
    assert_eq!(resumed.state.status, RunStatus::Blocked);
    assert_eq!(resumed.state.merge_repairs[0].phase, MergeRepairPhase::Failed);
    assert!(resumed.state.merge_repairs[0].failure.as_ref().unwrap().contains("saving repair commit failed"));
    assert_eq!(resumed.state.reviews.len(), runner.state.reviews.len());
    assert_eq!(resumed.state.pr_pushed_head, runner.state.pr_pushed_head);
    assert!(resumed.state.land_approval.is_none());
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(calls.lines().filter(|l| l.starts_with("pr merge")).all(|l| l.contains("--disable-auto")));
}
}

common::e2e! {
async fn merge_repair_resume_refuses_a_commit_added_after_the_saved_gate() {
    let (fx, runner, _) = held_pr(false, false).await;
    let mut verified = Runner::resume(&runner.state.id).unwrap();
    verified.execute().await.unwrap();
    assert_eq!(verified.state.merge_repairs[0].phase, MergeRepairPhase::Complete);
    let winner = verified.state.winner().unwrap().clone();
    let checked = magi::git::rev_parse(&winner.worktree, "HEAD").await.unwrap();
    assert_eq!(verified.state.gate_head.as_deref(), Some(checked.as_str()));
    let remote_before = magi::git::remote_head(&winner.worktree, "origin", &winner.branch).await.unwrap();
    // Model an interruption after the gate save, before publication/Complete.
    let decision = verified.state.land_approval.take().unwrap();
    Questions::open().update(&decision.question, |q| { q.abandon("simulate an interruption before the new decision"); Ok(()) }).unwrap();
    verified.state.merge_repairs[0].phase = MergeRepairPhase::Reviewing;
    verified.state.save().unwrap();
    magi::git::git(&winner.worktree, &["commit", "--allow-empty", "-m", "fix: unverified later commit"]).await.unwrap();
    let added = magi::git::rev_parse(&winner.worktree, "HEAD").await.unwrap();
    assert_ne!(added, checked);
    let events_before = verified.state.events.len();
    let mut resumed = Runner::resume(&verified.state.id).unwrap();
    resumed.execute().await.unwrap();
    assert_eq!(resumed.state.status, RunStatus::Blocked);
    assert_eq!(resumed.state.merge_repairs[0].phase, MergeRepairPhase::Failed);
    assert!(resumed.state.merge_repairs[0].failure.as_ref().unwrap().contains("changed after its recorded gate"));
    assert_eq!(magi::git::remote_head(&winner.worktree, "origin", &winner.branch).await.unwrap(), remote_before);
    assert_eq!(magi::git::rev_parse(&winner.worktree, "HEAD").await.unwrap(), added);
    assert!(resumed.state.land_approval.is_none());
    assert_eq!(resumed.state.gate_head.as_deref(), Some(checked.as_str()));
    assert_eq!(serde_json::to_value(&resumed.state.verification_history).unwrap(), serde_json::to_value(&verified.state.verification_history).unwrap());
    assert!(resumed.state.events[events_before..].iter().all(|e| !matches!(e.node.as_str(), "review" | "verify" | "gate" | "e2e")), "external changes must be held before refreshing verification");
    assert_eq!(std::fs::read_to_string(fx.tmp.path().join("forge/fixes")).unwrap().lines().count(), 1);
}
}

async fn decision_owner(runner: &mut Runner, fx: &common::Fixture) -> magi::queue::Task {
    let mut task = magi::queue::Task::new(
        "Existing PR".into(),
        runner.state.instruction.clone(),
        fx.repo.clone(),
        magi::queue::Source::Human,
    );
    // CLI resumes launch a standalone scheduler, which discovers config
    // afresh instead of using the saved run's config for disk admission.
    // Give it the same fixture settings as the daemon-driven scenarios,
    // while allowing a real daemon's later configuration changes to win.
    let config = fx.tmp.path().join("owner.toml");
    std::fs::write(&config, toml::to_string(&runner.state.config).unwrap()).unwrap();
    task.overrides = Some(magi::queue::RunOverrides {
        config: Some(config),
        inherit_daemon_options: true,
        ..Default::default()
    });
    task.runs.push(runner.state.id.clone());
    task.status = magi::queue::TaskStatus::Parked;
    runner.state.origin = Some(Origin::queue(&task.id));
    runner.state.save().unwrap();
    magi::queue::Queue::open().put(&mut task).unwrap();
    task
}

async fn serve_decision(fx: &common::Fixture, state: &RunState) {
    let config = fx.tmp.path().join("decision.toml");
    let mut cfg = state.config.clone();
    cfg.disk.min_free_bytes = 0;
    cfg.disk.auto_fold = false;
    std::fs::write(&config, toml::to_string(&cfg).unwrap()).unwrap();
    magi::daemon::serve_until(
        magi::daemon::Opts {
            repo: fx.repo.clone(),
            config: Some(config),
            once: true,
            worktrees_root: Some(fx.tmp.path().join("worktrees")),
            ..Default::default()
        },
        magi::daemon::Stop::new(),
    )
    .await
    .unwrap();
}

// Re-executed by the contention tests so the lease belongs to a different
// live process. Closing stdin releases it and lets the child exit normally.
#[test]
fn landing_verification_cache_holder() {
    use std::io::BufRead as _;
    let Some(home) = std::env::var_os("LANDING_CACHE_TEST_HOME") else {
        return;
    };
    magi::run::set_home(home.into());
    let cache = std::path::PathBuf::from(std::env::var_os("LANDING_CACHE_TEST_DIR").unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    if let Some(trigger) = std::env::var_os("LANDING_CACHE_TEST_TRIGGER") {
        std::fs::write(cache.join("holder-started"), "").unwrap();
        while !std::path::Path::new(&trigger).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "fixer did not signal cache holder"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    let owner = magi::cache::Owner::here("other-run", "gate", "gate", &cache, "other-head");
    let guard = loop {
        match magi::cache::try_acquire(&magi::run::home(), &cache, &owner).unwrap() {
            magi::cache::AcquireOutcome::Acquired(guard) => break guard,
            magi::cache::AcquireOutcome::Busy(_) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "fixer did not release cache"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    };
    std::fs::write(cache.join("holder-ready"), "").unwrap();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).unwrap();
    guard.release();
}

async fn landing_cache_contention_refunds_attempt(e2e: bool, immediate_repair: bool) {
    let (fx, mut runner, question) = held_pr_choice(false, false, "merge").await;
    Questions::open()
        .update(&question, |q| {
            q.status = magi::ask::QuestionStatus::Open;
            q.answer = None;
            q.answered_at = None;
            Ok(())
        })
        .unwrap();
    let cache = fx.tmp.path().join("verification-cache");
    std::fs::create_dir(&cache).unwrap();
    let trigger = cache.join("repair-started");
    if immediate_repair {
        // Acquire only after the initial gate has failed and released its
        // cache lease. The holder then waits for the fixer wave to release
        // its own lease, before the subsequent repair verification starts.
        let agent = fx.tmp.path().join("mock-agent.sh");
        let script = std::fs::read_to_string(&agent).unwrap();
        let prefix = format!(
            "#!/bin/sh\nif grep -q 'failed the verification gate' \"$MAGI_PROMPT_FILE\"; then\n  touch {}\nfi",
            trigger.display(),
        );
        std::fs::write(agent, script.replacen("#!/bin/sh", &prefix, 1)).unwrap();
    }
    let started = fx.tmp.path().join("verification-started");
    let command = format!(
        "CARGO_TARGET_DIR={} touch {}",
        cache.display(),
        started.display()
    );
    runner.state.config.graph.timeout_resource_wait = 1;
    runner.state.parked = false;
    runner.state.status = RunStatus::Blocked;
    runner.state.merge.as_mut().unwrap().ok = false;
    if e2e {
        runner.state.config.verify.e2e = vec![command];
        if immediate_repair {
            // Fail the real landing gate and let the fixture's gate fixer
            // commit gatefix.txt before e2e tries to acquire the busy cache.
            runner.state.config.verify.gate =
                vec!["test -f gatefix.txt || { echo 'gatefix.txt needs repair'; exit 1; }".into()];
            runner.state.config.graph.gate_fix_rounds = 1;
            runner.state.gate_ran = false;
            runner.state.gate_head = None;
        } else {
            runner.state.gate_repair_e2e = Some(magi::run::GateRepairE2e::new(
                runner.state.land_approval.as_ref().unwrap().head.clone(),
                false,
                Vec::new(),
            ));
        }
    } else {
        runner.state.config.verify.gate = vec![command];
        runner.state.gate_ran = false;
        runner.state.gate_head = None;
    }
    let mut task = decision_owner(&mut runner, &fx).await;
    task.release_operator("test", None);
    magi::queue::Queue::open().put(&mut task).unwrap();
    let mut holder_command = std::process::Command::new(std::env::current_exe().unwrap());
    if immediate_repair {
        holder_command.env("LANDING_CACHE_TEST_TRIGGER", &trigger);
    }
    let mut holder = holder_command
        .args([
            "--exact",
            "landing_verification_cache_holder",
            "--nocapture",
        ])
        .env("LANDING_CACHE_TEST_HOME", magi::run::home())
        .env("LANDING_CACHE_TEST_DIR", &cache)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let ready_file = if immediate_repair {
            "holder-started"
        } else {
            "holder-ready"
        };
        while !cache.join(ready_file).exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    if ready.is_ok() {
        serve_decision(&fx, &runner.state).await;
    }
    drop(holder.stdin.take());
    let output = holder.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    ready.expect("cache holder did not become ready");

    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    let disk = RunState::load(&runner.state.id).unwrap();
    assert_eq!(
        owner.attempts, task.attempts,
        "resource waits must refund the attempt"
    );
    assert_eq!(owner.status, magi::queue::TaskStatus::Held);
    assert_eq!(owner.hold_source, Some(magi::queue::HoldSource::Machine));
    assert_eq!(owner.runs, task.runs);
    assert_eq!(
        disk.resource_block.as_ref().unwrap().node,
        if e2e { "e2e" } else { "gate" }
    );
    let outcomes = if e2e {
        &disk.gate_repair_e2e.as_ref().unwrap().outcomes
    } else {
        &disk.gate
    };
    assert!(outcomes.iter().any(|outcome| outcome.resource_blocked));
    let worktree = &disk.winner().unwrap().worktree;
    assert!(!started.exists());
    let local = magi::git::rev_parse(worktree, "HEAD").await.unwrap();
    if immediate_repair {
        assert_eq!(disk.gate_fixes.len(), 1);
        assert!(disk.gate_fixes[0].committed);
        assert_ne!(&local, disk.pr_pushed_head.as_ref().unwrap());
        assert_eq!(disk.gate_repair_e2e.as_ref().unwrap().head, local);
    } else {
        assert_eq!(&local, disk.pr_pushed_head.as_ref().unwrap());
    }
    assert_eq!(
        magi::git::remote_head(worktree, "origin", disk.pr_branch().unwrap())
            .await
            .unwrap(),
        disk.pr_pushed_head
    );

    // Once the real lease is free, releasing the task retries the same run.
    let mut released = owner;
    released.release_operator("test", None);
    magi::queue::Queue::open().put(&mut released).unwrap();
    serve_decision(&fx, &disk).await;
    let resumed = RunState::load(&disk.id).unwrap();
    assert!(resumed.resource_block.is_none(), "{:?}", resumed.events);
    assert!(resumed.parked, "{:?}", resumed.events);
    assert!(started.exists());
    if immediate_repair {
        assert_eq!(resumed.gate_fixes.len(), 1);
        assert!(resumed.gate_repair_e2e.as_ref().unwrap().passed);
        assert_eq!(resumed.gate_head, resumed.pr_pushed_head);
        assert_eq!(resumed.land_approval.as_ref().unwrap().head, local);
    }
    assert_eq!(
        magi::queue::Queue::open().get(&task.id).unwrap().runs,
        task.runs
    );
}

common::e2e! {
async fn landing_gate_cache_contention_spends_no_attempt() {
    landing_cache_contention_refunds_attempt(false, false).await;
}
}

common::e2e! {
async fn landing_post_repair_e2e_cache_contention_spends_no_attempt() {
    landing_cache_contention_refunds_attempt(true, false).await;
}
}

common::e2e! {
async fn landing_immediate_repair_e2e_cache_contention_spends_no_attempt() {
    landing_cache_contention_refunds_attempt(true, true).await;
}
}

common::e2e! {
async fn decision_cli_hold_survives_head_change_and_daemon_settles_manual_hold() {
    let (fx, mut runner, question) = held_pr_choice(false, false, "hold").await;
    let task = decision_owner(&mut runner, &fx).await;
    let w = runner.state.winner().unwrap();
    std::fs::write(w.worktree.join("external.txt"), "changed after card").unwrap();
    magi::git::commit_all(&w.worktree, "fix: change after decision").await.unwrap();
    assert!(magi::git::push(&w.worktree, "origin", &w.branch).await.unwrap().ok());
    serve_decision(&fx, &runner.state).await;
    let disk = RunState::load(&runner.state.id).unwrap();
    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(disk.status, RunStatus::Blocked);
    assert_eq!(owner.status, magi::queue::TaskStatus::Held);
    assert!(owner.operator_held());
    assert!(owner.action_applied(&question));
    assert_eq!(disk.pr.as_ref().unwrap().state, "open");
    assert!(disk.merge_repairs.is_empty());
    assert!(!fx.tmp.path().join("forge/fixes").exists());
    assert!(!fx.tmp.path().join("forge/closed").exists());
    assert_eq!(Questions::open().get(&question).unwrap().resolution().as_deref(), Some("hold"));
}
}

common::e2e! {
async fn decision_cli_withdraw_closes_and_terminates_only_after_confirmation() {
    let (fx, mut runner, question) = held_pr_choice(false, false, magi::merge_decision::WITHDRAW).await;
    let mut task = decision_owner(&mut runner, &fx).await;
    let home = magi::run::home();
    let queue = magi::queue::Queue::open();
    let talks = magi::talk::Talks::open();
    let chat = magi::talk::begin(&talks, &fx.config, fx.repo.clone(), Some("alpha")).unwrap();
    task.chat = Some(chat.id.clone()); queue.put(&mut task).unwrap();
    magi::task_chat::sweep(&queue, &talks, &Questions::open(), &home);
    // The CLI already recorded a fresh answer before task association. A
    // migration sweep must retain it, without requiring another owner answer.
    assert_eq!(Questions::open().get(&question).unwrap().resolution().as_deref(), Some(magi::merge_decision::WITHDRAW));
    assert!(magi::chat_control::decide(&talks, &home, &chat.id, &question, magi::merge_decision::WITHDRAW).is_err(), "a second answer must stay rejected");
    let outbox = magi::task_inquiry::Outbox::at(&home);
    assert_eq!(outbox.get(&question).unwrap().decision.unwrap().status, magi::task_decision::Status::Queued);
    serve_decision(&fx, &runner.state).await;
    let disk = RunState::load(&runner.state.id).unwrap();
    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(owner.status, magi::queue::TaskStatus::Done);
    assert_eq!(disk.pr.as_ref().unwrap().state, "closed");
    assert!(disk.merge_decision.as_ref().unwrap().closed);
    assert!(owner.action_applied(&question));
    assert!(Runner::resume(&disk.id).is_err(), "retired execution must never resume");
    assert_eq!(owner.instruction, task.instruction);
    assert_eq!(owner.runs, task.runs);
    let calls = std::fs::read(fx.tmp.path().join("forge/calls")).unwrap();
    for _ in 0..2 {
        magi::task_chat::sweep(&queue, &talks, &Questions::open(), &home);
        magi::chat_control::reconcile_decisions(&queue, &home).unwrap();
        let projected = magi::task_inquiry::Outbox::at(&home).get(&question).unwrap().decision.unwrap();
        assert_eq!(projected.status, magi::task_decision::Status::Resolved, "{projected:?}; receipt={:?}; source={:?}", disk.merge_decision, Questions::open().get(&question).unwrap());
        assert_eq!(std::fs::read(fx.tmp.path().join("forge/calls")).unwrap(), calls, "receipt reconciliation must not close again");
    }
}
}

common::e2e! {
async fn decision_withdraw_failure_holds_without_terminating_or_repairing() {
    let (fx, mut runner, question) = held_pr_choice(false, false, magi::merge_decision::WITHDRAW).await;
    let mut task = decision_owner(&mut runner, &fx).await;
    let home = magi::run::home(); let queue = magi::queue::Queue::open(); let talks = magi::talk::Talks::open();
    let chat = magi::talk::begin(&talks, &fx.config, fx.repo.clone(), Some("alpha")).unwrap();
    task.chat = Some(chat.id.clone()); queue.put(&mut task).unwrap();
    magi::task_chat::sweep(&queue, &talks, &Questions::open(), &home);
    // Use the fresh CLI answer retained through migration; a second chat
    // answer must not be needed to exercise a failed withdrawal.
    let source = Questions::open().get(&question).unwrap();
    assert_eq!(source.resolution().as_deref(), Some(magi::merge_decision::WITHDRAW));
    assert!(magi::chat_control::decide(&talks, &home, &chat.id, &question, magi::merge_decision::WITHDRAW).is_err(), "a second answer must stay rejected");
    let accepted = magi::task_inquiry::Outbox::at(&home).get(&question).unwrap().decision.unwrap();
    assert_eq!(accepted.request, Some(format!("decision: {}", magi::merge_decision::WITHDRAW)));
    assert_eq!(accepted.source_answer_at, source.answered_at);
    assert_eq!(accepted.status, magi::task_decision::Status::Queued);
    std::fs::write(fx.tmp.path().join("forge/refuse-close"), "").unwrap();
    serve_decision(&fx, &runner.state).await;
    let disk = RunState::load(&runner.state.id).unwrap();
    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(owner.status, magi::queue::TaskStatus::Held);
    assert!(owner.operator_held());
    assert!(!disk.merge_decision.as_ref().unwrap().closed);
    assert_eq!(disk.pr.as_ref().unwrap().state, "open");
    assert!(!fx.tmp.path().join("forge/fixes").exists());
    for _ in 0..2 {
        magi::task_chat::sweep(&queue, &talks, &Questions::open(), &home);
        assert_eq!(magi::task_inquiry::Outbox::at(&home).get(&question).unwrap().decision.unwrap().status, magi::task_decision::Status::Queued, "unconfirmed closure must remain pending");
    }
}
}

common::e2e! {
async fn decision_reimplementation_retires_owner_before_requeue_and_preserves_selection() {
    let (fx, mut runner, question) = held_pr_choice(false, false, "reimplement:beta").await;
    let task = decision_owner(&mut runner, &fx).await;
    serve_decision(&fx, &runner.state).await;
    let disk = RunState::load(&runner.state.id).unwrap();
    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(owner.status, magi::queue::TaskStatus::Queued);
    assert!(owner.fresh_start);
    let pin = owner.replacement.as_ref().unwrap();
    assert_eq!(pin.agent, "beta");
    assert_eq!(pin.question, question);
    assert_eq!(pin.run, disk.id);
    assert!(pin.context.contains("Review evidence"));
    assert_eq!(owner.instruction, task.instruction);
    assert!(disk.driver_exited);
    assert!(disk.merge_decision.as_ref().unwrap().closed);
    assert!(Runner::resume(&disk.id).is_err());
    // Replaying crash recovery must not mint an attempt or acquire ownership.
    let mut replay = owner.clone();
    magi::daemon::finish_attempt(3, &magi::queue::Queue::open(), &mut replay, &disk, &[], Ok(()));
    assert_eq!(replay.runs, task.runs);
    assert_eq!(replay.replacement.as_ref().unwrap().agent, "beta");
    let mut next = disk.clone();
    next.replaces = Some(pin.clone());
    assert_ne!(next.task_pr_branch(), disk.task_pr_branch(), "new PR uses a distinct public branch");
    // Real daemon dispatch must keep the pin even though other agents work.
    let mut dispatch = runner.state.clone();
    for agent in &mut dispatch.config.agents {
        if agent.id == "beta" { agent.env.insert("MOCK_QUOTA_SEAT".into(), "impl-A".into()); }
    }
    serve_decision(&fx, &dispatch).await;
    let after = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(after.status, magi::queue::TaskStatus::Held, "error={:?}; hold={:?}; runs={:?}; pin={:?}", after.last_error, after.hold_reason, after.runs, after.replacement);
    assert!(!after.operator_held());
    assert_eq!(after.hold_source, Some(magi::queue::HoldSource::Machine));
    assert_eq!(after.attempts, owner.attempts, "unavailable implementer refunds the attempt");
    assert!(after.hold_reason.as_deref().unwrap().contains("agent usage limit"));
    assert_eq!(after.runs.len(), 2);
    let replacement = RunState::load(after.runs.last().unwrap()).unwrap();
    assert_eq!(replacement.candidates.len(), 1);
    assert_eq!(replacement.candidates[0].agent, "beta");
    assert!(replacement.handovers.is_empty());
    assert_eq!(replacement.task_instruction.as_deref(), Some(task.instruction.as_str()));
    assert!(replacement.config.graph.land_approval);
    let old = RunState::load(&disk.id).unwrap();
    assert_eq!(old.merge_decision.as_ref().unwrap().replacement_run.as_deref(), Some(replacement.id.as_str()));
    // Explicit release after quota recovery retries the same pinned attempt.
    let mut recovered = replacement.clone();
    for agent in &mut recovered.config.agents { agent.env.remove("MOCK_QUOTA_SEAT"); }
    recovered.config.merge.mode = MergeMode::None;
    recovered.save().unwrap();
    // Subscription recovery includes expiry of the machine-wide cooldown,
    // which now survives scheduler replacement instead of resetting in memory.
    let expired = magi::run::home().join("task-quota-cooldown.json");
    std::fs::write(expired, serde_json::to_vec(
        &(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1)),
    ).unwrap()).unwrap();
    let mut released = after.clone();
    released.release_operator("quota-restored", None);
    magi::queue::Queue::open().put(&mut released).unwrap();
    serve_decision(&fx, &runner.state).await;
    let done = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(done.runs, after.runs, "release must not mint another replacement");
    let resumed = RunState::load(&replacement.id).unwrap();
    assert_eq!(resumed.candidates[0].agent, "beta");
    assert!(resumed.candidates[0].commits > 0);
    assert!(resumed.handovers.is_empty());

}
}

common::e2e! {
async fn decision_replacement_missing_agent_holds_before_minting_an_attempt() {
    let (fx, mut runner, _) = held_pr_choice(false, false, "reimplement:beta").await;
    let task = decision_owner(&mut runner, &fx).await;
    serve_decision(&fx, &runner.state).await;
    let mut dispatch = runner.state.clone();
    dispatch.config.agents.retain(|agent| agent.id != "beta");
    serve_decision(&fx, &dispatch).await;
    let after = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(after.status, magi::queue::TaskStatus::Held, "error={:?}; hold={:?}; runs={:?}; pin={:?}", after.last_error, after.hold_reason, after.runs, after.replacement);
    assert!(after.operator_held());
    assert_eq!(after.runs, task.runs);
    assert!(after.hold_reason.as_ref().unwrap().contains("beta"));
    assert!(after.hold_reason.as_ref().unwrap().contains("unavailable"));
}
}

common::e2e! {
async fn decision_cli_stale_merge_answer_never_authorizes_a_changed_head() {
    let (fx, mut runner, question) = held_pr_choice(false, false, "merge").await;
    let task = decision_owner(&mut runner, &fx).await;
    let w = runner.state.winner().unwrap();
    std::fs::write(w.worktree.join("after-approval.txt"), "new head").unwrap();
    magi::git::commit_all(&w.worktree, "fix: move head after approval").await.unwrap();
    let updated = magi::git::rev_parse(&w.worktree, "HEAD").await.unwrap();
    assert!(magi::git::push(&w.worktree, "origin", &w.branch).await.unwrap().ok());
    serve_decision(&fx, &runner.state).await;
    let disk = RunState::load(&runner.state.id).unwrap();
    assert!(disk.parked);
    assert_ne!(disk.land_approval.as_ref().unwrap().question, question);
    assert_eq!(disk.land_approval.as_ref().unwrap().head, updated);
    assert_eq!(disk.gate_head.as_ref(), Some(&updated));
    assert_eq!(disk.pr_pushed_head.as_ref(), Some(&updated));
    assert_ne!(disk.status, RunStatus::Merged);
    assert_eq!(magi::queue::Queue::open().get(&task.id).unwrap().runs, task.runs);
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(calls.lines().filter(|l| l.starts_with("pr merge")).all(|l| l.contains("--disable-auto")));
}
}

common::e2e! {
async fn decision_withdraw_answer_resumes_a_manually_held_owner_only_to_close() {
    let (fx, mut runner, question) = held_pr_choice(false, false, magi::merge_decision::WITHDRAW).await;
    let mut task = decision_owner(&mut runner, &fx).await;
    Questions::open().update(&question, |q| {
        q.status = magi::ask::QuestionStatus::Open;
        q.answer = None;
        q.answered_at = None;
        Ok(())
    }).unwrap();
    task.hold_manual(Some("Decision deferred".into()));
    task.set_implementers(2, &runner.state.config).unwrap();
    magi::queue::Queue::open().put(&mut task).unwrap();
    let answer = common::magi_cli(&magi::run::home())
        .args(["answer", &question, "--reply", magi::merge_decision::WITHDRAW])
        .env_remove("MAGI_RUN").env_remove("MAGI_NODE")
        .output().unwrap();
    assert!(answer.status.success(), "{}", String::from_utf8_lossy(&answer.stderr));
    serve_decision(&fx, &runner.state).await;
    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(owner.status, magi::queue::TaskStatus::Done, "{:?}", owner.hold_reason);
    assert_eq!(owner.runs, task.runs);
    assert!(RunState::load(&runner.state.id).unwrap().merge_decision.unwrap().closed);
    assert!(!fx.tmp.path().join("forge/fixes").exists());
}
}

common::e2e! {
async fn decision_replacement_crash_checkpoint_does_not_start_a_second_attempt() {
    let (fx, mut runner, _) = held_pr_choice(false, false, "reimplement:beta").await;
    let task = decision_owner(&mut runner, &fx).await;
    serve_decision(&fx, &runner.state).await;
    let mut old = RunState::load(&runner.state.id).unwrap();
    // A driver minted the next run and crashed before linking the task.
    old.merge_decision.as_mut().unwrap().replacement_run = Some("unlinked-attempt".into());
    old.save().unwrap();
    serve_decision(&fx, &runner.state).await;
    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(owner.status, magi::queue::TaskStatus::Held);
    assert!(owner.operator_held());
    assert_eq!(owner.runs, task.runs);
    assert!(owner.hold_reason.as_ref().unwrap().contains("ownership"));
    assert!(Runner::resume(&old.id).is_err());
}
}

fn run_cli(fx: &common::Fixture, args: &[&str]) {
    let output = common::magi_cli(&magi::run::home())
        .args(args)
        .current_dir(&fx.repo)
        .env_remove("MAGI_RUN")
        .env_remove("MAGI_NODE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn approval_gate_late_stop(choice: &str, during_gate: bool) {
    let (fx, mut runner, question) = held_pr_choice(false, false, choice).await;
    // CLI resume also checks admission using discovered config, separately
    // from the saved run's config. Isolate that threshold in its fixture home.
    let config_dir = magi::run::home().join("config/magi");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[disk]\nmin_free_bytes = 0\n",
    )
    .unwrap();
    let task = decision_owner(&mut runner, &fx).await;
    Questions::open()
        .update(&question, |q| {
            q.status = magi::ask::QuestionStatus::Open;
            q.answer = None;
            q.answered_at = None;
            Ok(())
        })
        .unwrap();
    // The first owner_stop sees an open card. Disarming this saved arm is
    // the await between that read and approval_gate reading the card again.
    if during_gate {
        runner.state.gate_ran = false;
        runner.state.gate_head = None;
        runner.state.config.verify.gate = vec![r#"rm "$REPAIR_FORGE/late-answer" && (unset MAGI_RUN MAGI_NODE MAGI_SEAT; cd "$REPAIR_HOME" && "$REPAIR_CLI" answer "$REPAIR_LATE_QUESTION" --reply "$REPAIR_LATE_CHOICE")"#.into()];
    } else {
        runner.state.land_armed_head =
            Some(runner.state.land_approval.as_ref().unwrap().head.clone());
    }
    runner.state.save().unwrap();
    std::fs::write(fx.tmp.path().join("forge/late-answer"), "").unwrap();
    // SAFETY: this test owns an isolated child; the callback runs after these writes.
    unsafe {
        std::env::set_var("REPAIR_LATE_QUESTION", &question);
        std::env::set_var("REPAIR_LATE_CHOICE", choice);
    }
    run_cli(&fx, &["run", "--resume", &runner.state.id]);
    let disk = RunState::load(&runner.state.id).unwrap();
    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    assert!(
        !fx.tmp.path().join("forge/late-answer").exists(),
        "CLI answer callback did not run"
    );
    assert_eq!(
        Questions::open()
            .get(&question)
            .unwrap()
            .resolution()
            .as_deref(),
        Some(choice)
    );
    let decision = disk
        .merge_decision
        .as_ref()
        .expect("late stop must be consumed");
    assert_eq!(decision.question, question);
    assert_eq!(decision.choice, choice);
    assert!(
        decision.closed,
        "closure must be confirmed before settling the action"
    );
    assert_eq!(disk.pr.as_ref().unwrap().state, "closed");
    assert_eq!(owner.runs, task.runs);
    if choice == magi::merge_decision::WITHDRAW {
        assert_eq!(owner.status, magi::queue::TaskStatus::Done);
    } else {
        assert_eq!(owner.status, magi::queue::TaskStatus::Queued);
        assert_eq!(owner.replacement.as_ref().unwrap().agent, "beta");
    }
    assert!(!fx.tmp.path().join("forge/fixes").exists());
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(
        calls
            .lines()
            .filter(|line| line.starts_with("pr merge"))
            .all(|line| line.contains("--disable-auto"))
    );
}

common::e2e! {
async fn decision_review_late_withdraw_at_approval_gate_closes_the_pr() {
    approval_gate_late_stop(magi::merge_decision::WITHDRAW, false).await;
}
}

common::e2e! {
async fn decision_review_late_reimplementation_at_approval_gate_requeues_the_owner() {
    approval_gate_late_stop("reimplement:beta", false).await;
}
}

common::e2e! {
async fn decision_review_late_withdraw_during_landing_gate_closes_the_pr() {
    approval_gate_late_stop(magi::merge_decision::WITHDRAW, true).await;
}
}

common::e2e! {
async fn decision_review_late_reimplementation_during_landing_gate_requeues_the_owner() {
    approval_gate_late_stop("reimplement:beta", true).await;
}
}

common::e2e! {
async fn decision_repair_answer_survives_a_landing_base_advance() {
    let (fx, runner, question) = held_pr(false, false).await;
    let old_head = runner.state.land_approval.as_ref().unwrap().head.clone();
    magi::git::git(&fx.repo, &["checkout", "main"]).await.unwrap();
    std::fs::write(fx.repo.join("base-advance.txt"), "new base").unwrap();
    magi::git::commit_all(&fx.repo, "test: advance base").await.unwrap();
    assert!(magi::git::push(&fx.repo, "origin", "main").await.unwrap().ok());

    let mut resumed = Runner::resume(&runner.state.id).unwrap();
    resumed.execute().await.unwrap();
    assert_eq!(resumed.state.id, runner.state.id);
    assert_eq!(resumed.state.merge_repairs.len(), 1, "{:?}", resumed.state.events);
    let repair = &resumed.state.merge_repairs[0];
    assert_eq!(repair.question, question);
    assert_eq!(repair.head, old_head);
    assert_eq!(repair.phase, MergeRepairPhase::Complete);
    assert!(fx.tmp.path().join("forge/fixes").exists());
    assert!(resumed.state.parked);
    let next = resumed.state.land_approval.as_ref().unwrap();
    assert_ne!(next.question, question);
    assert_ne!(next.head, old_head);
    assert!(Questions::open().get(&next.question).unwrap().status.open());
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(calls.lines().filter(|line| line.starts_with("pr merge")).all(|line| line.contains("--disable-auto")));
}
}

async fn resume_after_hold(via_daemon: bool) {
    let (fx, mut runner, old_question) = held_pr_choice(false, false, "hold").await;
    let task = decision_owner(&mut runner, &fx).await;
    serve_decision(&fx, &runner.state).await;
    let queue = magi::queue::Queue::open();
    let held = RunState::load(&runner.state.id).unwrap();
    assert_eq!(held.status, RunStatus::Blocked);
    assert!(held.merge_decision.is_some());
    assert!(queue.get(&task.id).unwrap().operator_held());
    // A quiet daemon cannot undo the owner's hold by itself.
    serve_decision(&fx, &held).await;
    assert!(queue.get(&task.id).unwrap().operator_held());
    assert_eq!(
        RunState::load(&held.id)
            .unwrap()
            .land_approval
            .as_ref()
            .unwrap()
            .question,
        old_question
    );
    if via_daemon {
        run_cli(&fx, &["task", "release", &task.id]);
        serve_decision(&fx, &held).await;
    } else {
        run_cli(&fx, &["run", "--resume", &held.id]);
    }
    let resumed = RunState::load(&held.id).unwrap();
    let owner = queue.get(&task.id).unwrap();
    assert_eq!(resumed.status, RunStatus::Landing, "{:?}", resumed.events);
    assert!(resumed.parked);
    assert!(resumed.merge_decision.is_none());
    let fresh = resumed.land_approval.as_ref().unwrap();
    assert_ne!(fresh.question, old_question);
    assert!(
        Questions::open()
            .get(&fresh.question)
            .unwrap()
            .status
            .open()
    );
    assert_eq!(
        Questions::open()
            .get(&old_question)
            .unwrap()
            .resolution()
            .as_deref(),
        Some("hold")
    );
    assert_eq!(owner.runs, task.runs, "resume must keep the same attempt");
    assert_eq!(owner.status, magi::queue::TaskStatus::Parked);
    assert_eq!(
        resumed.pr.as_ref().unwrap().url,
        held.pr.as_ref().unwrap().url
    );
    assert_eq!(resumed.reviews.len(), held.reviews.len());
    assert_eq!(resumed.gate_head, held.gate_head);
    assert!(resumed.merge_repairs.is_empty());
    assert!(!fx.tmp.path().join("forge/fixes").exists());
    assert!(!fx.tmp.path().join("forge/closed").exists());
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(
        calls
            .lines()
            .filter(|line| line.starts_with("pr merge"))
            .all(|line| line.contains("--disable-auto"))
    );
}

common::e2e! {
async fn decision_review_task_release_after_hold_requests_a_fresh_decision() {
    resume_after_hold(true).await;
}
}

common::e2e! {
async fn decision_review_cli_resume_after_hold_requests_a_fresh_decision() {
    resume_after_hold(false).await;
}
}

common::e2e! {
async fn decision_cli_hold_release_invalidates_prior_merge_consent_on_daemon_resume() {
    let (fx, mut runner, old_question) = held_pr_choice(false, false, "merge").await;
    let task = decision_owner(&mut runner, &fx).await;
    // The daemon has not consumed the merge answer. Hold and release through
    // the real CLI while it is stopped, without changing the reviewed head.
    run_cli(&fx, &["task", "hold", &task.id]);
    run_cli(&fx, &["task", "release", &task.id]);
    serve_decision(&fx, &runner.state).await;

    let resumed = RunState::load(&runner.state.id).unwrap();
    let fresh = resumed.land_approval.as_ref().unwrap();
    assert_ne!(fresh.question, old_question, "{:?}", resumed.events);
    assert_eq!(fresh.head, runner.state.land_approval.as_ref().unwrap().head);
    assert!(Questions::open().get(&fresh.question).unwrap().status.open());
    assert_eq!(Questions::open().get(&old_question).unwrap().resolution().as_deref(), Some("merge"));
    assert_eq!(resumed.status, RunStatus::Landing);
    assert!(resumed.parked);
    let owner = magi::queue::Queue::open().get(&task.id).unwrap();
    assert_eq!(owner.runs, task.runs);
    assert_eq!(owner.status, magi::queue::TaskStatus::Parked);
    assert!(!fx.tmp.path().join("forge/fixes").exists());
    assert!(!fx.tmp.path().join("forge/closed").exists());
    let calls = std::fs::read_to_string(fx.tmp.path().join("forge/calls")).unwrap();
    assert!(calls.lines().filter(|line| line.starts_with("pr merge")).all(|line| line.contains("--disable-auto")));
}
}

common::e2e! {
async fn an_invalid_embedded_worker_executable_stops_the_scheduler_without_retrying() {
    let guard = common::home_lock().await;
    let mut fx = common::fixture(guard, common::Judges::Unanimous, false);
    fx.config.disk.min_free_bytes = 0;
    fx.config.disk.auto_fold = false;
    fx.config.disk.cache_limit_bytes = 0;
    fx.config.daemon.max_deputies = 0;
    fx.config.daemon.release_stall_minutes = 0;
    fx.config.repos.fetch_interval = 0;
    let config = fx.tmp.path().join("startup.toml");
    std::fs::write(&config, toml::to_string(&fx.config).unwrap()).unwrap();
    let home = magi::run::home();
    let host_home = fx.tmp.path().join("host-home");
    std::fs::create_dir_all(&host_home).unwrap();
    let starts = fx.tmp.path().join("worker-starts");
    let broken = fx.tmp.path().join("not-a-worker");
    std::fs::write(
        &broken,
        "#!/bin/sh\nprintf 'started\\n' >> \"$MAGI_STARTUP_PROBE\"\necho 'worker executable rejected hidden arguments' >&2\nexit 2\n",
    ).unwrap();
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
    // SAFETY: this scene owns its process and no workers have been started.
    unsafe {
        std::env::set_var("HOME", &host_home);
        std::env::set_var("USERPROFILE", &host_home);
        std::env::set_var("MAGI_HOME", &home);
        std::env::set_var("MAGI_WORKER_EXE", &broken);
        std::env::set_var("MAGI_STARTUP_PROBE", &starts);
    }
    let queue = magi::queue::Queue::open();
    let mut task = magi::queue::Task::new(
        "Worker startup failure".into(),
        "create note.txt".into(),
        fx.repo.clone(),
        magi::queue::Source::Human,
    );
    queue.put(&mut task).unwrap();
    // Suppress only unrelated periodic work, as the daemon unit fixtures do.
    // The task still goes through the real dispatcher and detached OS spawn.
    let ticks = home.join("service-ticks");
    std::fs::create_dir_all(&ticks).unwrap();
    std::fs::write(
        ticks.join("daemon-conductor"),
        serde_json::to_vec(&jiff::Timestamp::now()).unwrap(),
    ).unwrap();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        magi::daemon::serve_until(
            magi::daemon::Opts {
                repo: fx.repo.clone(),
                config: Some(config),
                once: true,
                poll: std::time::Duration::from_secs(3600),
                worktrees_root: Some(fx.tmp.path().join("worktrees")),
                ..Default::default()
            },
            magi::daemon::Stop::new(),
        ),
    ).await.expect("startup failure must stop dispatch, not wait and reserve again");
    outcome.expect_err("an invalid worker must not report successful dispatch");
    assert_eq!(std::fs::read_to_string(starts).unwrap(), "started\n");
    let active = magi::worker::active(&home).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].key, format!("task:{}", task.id));
    assert_eq!(active[0].status, magi::worker::Status::Starting);
    let notices = magi::notices::Notices::open().list();
    notices.iter().find(|n| n.key == "loop:worker-startup")
        .expect("startup must leave a phone-visible notification after the scheduler stops");
    let worker_log = home.join("workers/jobs").join(&active[0].id).join("worker.log");
    assert!(std::fs::read_to_string(worker_log).unwrap()
        .contains("worker executable rejected hidden arguments"));
    let saved = queue.get(&task.id).unwrap();
    assert_eq!(saved.attempts, 0);
    assert!(saved.runs.is_empty());
    assert!(queue.claim(&task.id).is_ok(), "the stopped dispatcher releases its queue claim");
}
}
