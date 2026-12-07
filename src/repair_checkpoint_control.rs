//! Owner authorization to save one exact dirty repair snapshot
//! (`magi task control recover-repair`).
//!
//! The authorization binds the run, the retained `HEAD`, the snapshot tree
//! [`crate::repair_checkpoint`] reported, and the published PR head. It is
//! recorded in the run under the run's owner lock and maintenance claim, then
//! the run is queued through the ordinary pinned resume, so the daemon resumes
//! it under its own execution lease, where the binding is checked again before
//! anything is committed. A request id is idempotent: repeating it with the
//! same arguments reports the earlier application instead of granting twice.
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    git,
    land_sync_recovery::{GhPrObserver, PrObserver},
    queue::{Queue, Task},
    repair_checkpoint::{Authorization, Observed},
    run::{Liveness, RunState},
};

/// Validated recovery request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// Full retained run id.
    pub run: String,
    /// Full 40-character retained worktree `HEAD`.
    pub head: String,
    /// Full 40-character snapshot tree id reported by the hold.
    pub tree: String,
    /// Actor namespace (`"cli"` or chat talk id).
    pub actor: String,
    /// Durable idempotency key.
    pub request: String,
}

/// Result of an admission.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// Owning task after the pinned resume.
    pub task: Task,
    /// The same request had already been applied.
    pub repeated: bool,
}

/// Refused before anything durable was written.
#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub struct BeforeWrite(pub anyhow::Error);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Authorized,
    Applied,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Receipt {
    request: Request,
    phase: Phase,
    task: String,
    at: Timestamp,
}

/// Receipt path of one request.
pub fn receipt_path(home: &Path, actor: &str, request: &str) -> PathBuf {
    home.join("repair-recovery-controls")
        .join(actor)
        .join(format!("{request}.json"))
}

fn save_receipt(path: &Path, receipt: &Receipt) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(receipt)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

fn full_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Authorize saving one exact snapshot, observing the PR with `gh`.
pub async fn recover(queue: &Queue, home: &Path, request: Request) -> Result<Outcome> {
    recover_with(queue, home, request, &GhPrObserver).await
}

/// [`recover`] with an injectable PR observer.
pub async fn recover_with<O: PrObserver>(
    queue: &Queue,
    home: &Path,
    mut request: Request,
    observer: &O,
) -> Result<Outcome> {
    let before = |e: anyhow::Error| anyhow::Error::new(BeforeWrite(e));
    let refuse = |ok: bool, why: &str| {
        if ok {
            Ok(())
        } else {
            Err(before(anyhow!("{why}")))
        }
    };
    refuse(
        crate::run::is_run_id(&request.run),
        "repair recovery needs a full run id",
    )?;
    refuse(
        crate::ask::valid_asset_name(&request.actor)
            && crate::ask::valid_asset_name(&request.request),
        "recovery actor and request must be safe filenames of at most 64 bytes",
    )?;
    refuse(
        full_sha(&request.head) && full_sha(&request.tree),
        "repair recovery needs the full 40-character HEAD and tree ids from the hold",
    )?;
    request.head.make_ascii_lowercase();
    request.tree.make_ascii_lowercase();

    let path = receipt_path(home, &request.actor, &request.request);
    let dir = path.parent().context("receipt has no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| before(e.into()))?;
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))
        .map_err(|e| before(e.into()))?;
    crate::pr_head::try_lock_file(&lock)
        .map_err(|e| before(anyhow!("another control holds this request: {e}")))?;
    let key = format!("{}/{}", request.actor, request.request);

    let prior: Option<Receipt> = if path.exists() {
        let bytes = std::fs::read(&path)
            .with_context(|| format!("uncertain repair recovery receipt {}", path.display()))?;
        Some(serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "uncertain repair recovery receipt: corrupt JSON in {}; inspect before retrying",
                path.display()
            )
        })?)
    } else {
        None
    };
    if let Some(prior) = &prior {
        refuse(
            prior.request == request,
            "request ID already binds a different operation",
        )?;
        if prior.phase == Phase::Applied {
            return Ok(Outcome {
                task: queue.get(&prior.task)?,
                repeated: true,
            });
        }
    }

    let task = authorize(queue, home, &request, &key, observer, prior.is_none()).await?;
    let mut receipt = Receipt {
        request: request.clone(),
        phase: Phase::Authorized,
        task: task.clone(),
        at: Timestamp::now(),
    };
    save_receipt(&path, &receipt)?;
    ensure!(
        crate::resume::pin_queued(queue, &request.run, None, None)?,
        "no queued task owns run {}",
        request.run
    );
    receipt.phase = Phase::Applied;
    save_receipt(&path, &receipt)?;
    Ok(Outcome {
        task: queue.get(&task)?,
        repeated: false,
    })
}

/// Record the authorization in the run (once per key) and return the owning
/// task id. A key already recorded is accepted only with the same binding.
async fn authorize<O: PrObserver>(
    queue: &Queue,
    home: &Path,
    request: &Request,
    key: &str,
    observer: &O,
    fresh: bool,
) -> Result<String> {
    let wrap = |e: anyhow::Error| {
        if fresh {
            anyhow::Error::new(BeforeWrite(e))
        } else {
            e
        }
    };
    crate::task_reassign::ensure_current(queue, &request.run).map_err(wrap)?;
    let mut owners = queue
        .list()
        .into_iter()
        .filter(|t| t.execution_runs().last() == Some(&request.run));
    let task = owners
        .next()
        .context("run has no eligible latest task owner")
        .map_err(wrap)?;
    if owners.next().is_some() {
        return Err(wrap(anyhow!("run has ambiguous task ownership")));
    }
    let _owner = crate::pr_head::owner_lock(home, &request.run).map_err(wrap)?;
    let mut state = RunState::load_under(&request.run, home).map_err(wrap)?;
    crate::pr_head::ensure_owner_record(&state, None).map_err(wrap)?;
    let claimed =
        crate::daemon::is_working_on_other(home, &state.id, Timestamp::now()).map_err(wrap)?;
    if state.liveness_under(home, claimed) != Liveness::Dead {
        return Err(wrap(anyhow!("run is live or its ownership is unknown")));
    }
    let _execution = crate::driver::maintenance(home, &state.id).map_err(wrap)?;

    if let Some(existing) = state
        .dirty_repair
        .authorizations
        .iter()
        .find(|a| a.request == key)
    {
        ensure!(
            existing.head == request.head && existing.tree == request.tree,
            "uncertain repair recovery state: request `{key}` is recorded with another binding; inspect before retrying"
        );
        ensure!(
            existing.consumed_at.is_none() && existing.invalidated.is_none(),
            "repair recovery request `{key}` was already consumed or invalidated; it cannot queue again"
        );
        return Ok(task.id);
    }

    let checks = async {
        ensure!(
            state.status.resumable()
                && state.released_to.is_none()
                && state.retired_to.is_none()
                && state.pr_taken_over_by.is_none(),
            "run ownership is final"
        );
        ensure!(
            state
                .origin
                .as_ref()
                .and_then(|o| o.task.as_deref())
                .is_none_or(|owner| owner == task.id),
            "run belongs to another task"
        );
        let pr = state
            .pr
            .as_ref()
            .filter(|pr| pr.state == "open")
            .context("run has no open pull request on record")?;
        let pushed = state
            .pr_pushed_head
            .clone()
            .context("run has no recorded published PR head")?;
        let winner = state.winner().context("run has no retained winner")?;
        let live = match crate::repair_checkpoint::observe(&winner.worktree).await? {
            Observed::Dirty(live) => live,
            Observed::Clean { .. } => anyhow::bail!("retained worktree has no uncommitted changes"),
            Observed::Blocked { why, step, .. } => {
                anyhow::bail!("{why}; {step} before authorizing a save")
            }
        };
        ensure!(
            live.head == request.head && live.tree == request.tree,
            "retained worktree changed since the hold (now tree {} on {}); inspect it again",
            live.tree,
            live.head
        );
        let branch = git::rev_parse(&state.repo, &format!("refs/heads/{}", winner.branch)).await?;
        ensure!(
            branch == live.head,
            "retained worktree does not match the winner branch"
        );
        ensure!(
            git::ancestry(&winner.worktree, &pushed, &live.head).await?,
            "retained HEAD does not descend from the published PR head"
        );
        let observed = observer.observe_pr(&state.repo, &pr.url).await?;
        ensure!(
            observed.open && observed.url == pr.url && observed.number == pr.number,
            "the pull request is no longer the open PR this run recorded"
        );
        ensure!(
            observed.head.eq_ignore_ascii_case(&pushed),
            "published PR head ({}) does not match the recorded published head ({pushed})",
            observed.head
        );
        Ok(pushed)
    };
    let pushed = checks.await.map_err(wrap)?;

    if let Some(previous) = state
        .dirty_repair
        .authorizations
        .last_mut()
        .filter(|a| a.consumed_at.is_none() && a.invalidated.is_none())
    {
        previous.invalidated = Some(format!("superseded by {key}"));
    }
    state.dirty_repair.authorizations.push(Authorization {
        request: key.to_owned(),
        task: task.id.clone(),
        head: request.head.clone(),
        tree: request.tree.clone(),
        pr_head: pushed,
        at: Timestamp::now(),
        consumed_at: None,
        invalidated: None,
    });
    state.dirty_repair.saves = 0;
    state.event(
        "repair-checkpoint",
        format!(
            "owner authorized saving tree {} on {} ({key}); the resumed run commits exactly that snapshot, then fresh review, E2E, gate and merge approval are required",
            &request.tree[..8],
            &request.head[..8]
        ),
    );
    state.save_under(home)?;
    Ok(task.id)
}
