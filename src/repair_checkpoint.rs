//! Launcher-owned dirty checkpoint of an interrupted merge repair.
//!
//! The launcher records the exact `HEAD` and the tree of the worktree (built in
//! a throwaway index) the moment the fixer returned, before it tries to save
//! the work as a commit. Only a worktree that still matches that record is
//! saved again; anything else, or a missing record, is left untouched.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    git,
    run::{MergeRepairPhase, RunState},
};

/// Saves attempted for one checkpoint, counting an attempt before it runs.
pub const MAX_RECOVERIES: u8 = 2;

/// Dirty repair work the launcher observed and has not yet committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Approval question whose repair request owns the attempt.
    pub question: String,
    /// `HEAD` the dirty tree sits on.
    pub head: String,
    /// Tree id of `HEAD` plus every non-ignored change.
    pub tree: String,
    /// Save attempts reserved so far.
    #[serde(default)]
    pub recoveries: u8,
    /// Last observed worktree evidence when recovery was held.
    #[serde(default)]
    pub held: Option<serde_json::Value>,
}

/// What [`recover`] decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The work is committed on top of the checkpoint head.
    Recovered,
    /// Nothing was changed; the text names the one next step.
    Hold(String),
}

/// Record the dirty worktree of the repair that is `Fixing`. A clean tree
/// clears any older record.
pub async fn capture(state: &mut RunState) -> Result<()> {
    let Some(repair) = state
        .merge_repairs
        .last()
        .filter(|r| r.phase == MergeRepairPhase::Fixing)
    else {
        return Ok(());
    };
    let question = repair.question.clone();
    let wt = state
        .winner()
        .context("repair has no winner")?
        .worktree
        .clone();
    let head = git::rev_parse(&wt, "HEAD").await?;
    let tree = git::worktree_tree(&wt).await?;
    state.repair_checkpoint =
        (tree != git::rev_parse(&wt, "HEAD^{tree}").await?).then_some(Checkpoint {
            question,
            head,
            tree,
            recoveries: 0,
            held: None,
        });
    state.save()
}

/// Commit the checkpointed work, only when the worktree is provably the one
/// the launcher recorded. The caller holds the repository lease.
pub async fn recover(state: &mut RunState, index: usize) -> Result<Outcome> {
    let request = state.merge_repairs[index].clone();
    let checkpoint = state
        .repair_checkpoint
        .clone()
        .filter(|c| c.question == request.question)
        .context("no launcher snapshot belongs to this repair")?;
    let wt = state
        .winner()
        .context("repair has no winner")?
        .worktree
        .clone();
    if !git::is_ancestor(&wt, &request.head, &checkpoint.head).await {
        return Ok(Outcome::Hold("recorded repair head is not descended from the authorized head; inspect the retained branch".into()));
    }
    let head = git::rev_parse(&wt, "HEAD").await?;
    let tree = git::worktree_tree(&wt).await?;
    if head != checkpoint.head {
        // A crash after the save: require the exact recorded tree, not
        // merely a reserved attempt.
        let committed = git::rev_parse(&wt, "HEAD^{tree}").await?;
        let parent = git::rev_parse(&wt, "HEAD^").await.ok();
        if parent.as_deref() == Some(checkpoint.head.as_str())
            && tree == committed
            && committed == checkpoint.tree
        {
            return Ok(settle(state, &head));
        }
        return Ok(Outcome::Hold(format!(
            "HEAD moved from {} to {} after magi recorded the dirty repair; nothing was changed. \
             Inspect `git -C {} log` and the PR head, then run an explicit review",
            short(&checkpoint.head),
            short(&head),
            wt.display()
        )));
    }
    if tree != checkpoint.tree {
        return Ok(Outcome::Hold(format!(
            "the worktree differs from the snapshot {} magi saved for this repair, so it may hold foreign edits; nothing was changed. \
             Review `git -C {} status`, commit or discard the differences, then run an explicit review",
            short(&checkpoint.tree),
            wt.display()
        )));
    }
    if checkpoint.recoveries >= MAX_RECOVERIES {
        return Ok(Outcome::Hold(format!(
            "saving the repair failed {} times; the dirty tree is kept. Fix the cause (for example a stale `index.lock`) \
             and commit it yourself in {}, then run an explicit review",
            checkpoint.recoveries,
            wt.display()
        )));
    }
    // Reserve the attempt before the commit so a crash cannot repeat it freely.
    if let Some(c) = state.repair_checkpoint.as_mut() {
        c.recoveries += 1;
    }
    state.save()?;
    let rescue = match git::rescue_commit(&wt, "magi: preserve interrupted repair").await {
        Ok(rescue) => rescue,
        Err(e) => {
            return Ok(Outcome::Hold(format!(
                "saving the recorded repair failed: {e:#}; the dirty tree is kept. {}",
                if checkpoint.recoveries + 1 >= MAX_RECOVERIES {
                    "Automatic save budget exhausted; inspect and commit the retained changes yourself, then resume this run for fresh verification"
                } else {
                    "Resolve the cause, then resume this run to retry"
                }
            )));
        }
    };
    state.note_withheld("repair", &rescue.withheld);
    let after = git::rev_parse(&wt, "HEAD").await?;
    if !rescue.committed || after == checkpoint.head {
        return Ok(Outcome::Hold(
            "the recorded repair has nothing magi may commit (only withheld files); nothing was changed. Decide the files' fate, then run an explicit review".into(),
        ));
    }
    Ok(settle(state, &after))
}

fn settle(state: &mut RunState, head: &str) -> Outcome {
    state.repair_checkpoint = None;
    state.event(
        "repair",
        format!(
            "saved the interrupted repair as {}; fresh review, gate and merge approval are required",
            short(head)
        ),
    );
    Outcome::Recovered
}

pub(crate) fn authorized(state: &RunState, request: &crate::run::MergeRepair) -> bool {
    crate::ask::Questions::open()
        .get_for_effects(&request.question)
        .is_ok_and(|q| {
            q.run == state.id
                && q.status == crate::ask::QuestionStatus::Answered
                && crate::land::approval(q.resolution().as_deref()) == crate::land::Approval::Repair
                && q.merge_target
                    .is_some_and(|target| target.pr == request.pr && target.head == request.head)
        })
}

pub(crate) async fn observation(wt: &std::path::Path) -> serde_json::Value {
    let head = git::rev_parse(wt, "HEAD").await.ok();
    let tree = git::worktree_tree(wt).await.ok();
    let lock = git::git(wt, &["rev-parse", "--absolute-git-dir"])
        .await
        .ok()
        .map(|dir| std::path::Path::new(&dir).join("index.lock").exists());
    serde_json::json!({"head": head, "tree": tree, "index_lock": lock})
}

pub(crate) async fn evidence_changed(state: &RunState) -> bool {
    let Some(checkpoint) = &state.repair_checkpoint else {
        return false;
    };
    let Some(held) = &checkpoint.held else {
        return true;
    };
    let Some(winner) = state.winner() else {
        return false;
    };
    &observation(&winner.worktree).await != held
}

fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

impl RunState {
    /// A failed save left a recorded dirty repair that may be retried.
    pub(crate) fn repair_checkpoint_pending(&self) -> bool {
        self.merge_repairs.last().is_some_and(|r| {
            r.phase == MergeRepairPhase::Failed
                && self
                    .repair_checkpoint
                    .as_ref()
                    .is_some_and(|c| c.question == r.question)
        })
    }
}
