//! Launcher-owned recovery of a repair writer's uncommitted work.
//!
//! A land fix round or merge repair runs a writing seat in the winner's own
//! worktree. Before the seat starts on a clean tree the launcher records which
//! repair it is and the exact `HEAD` ([`begin`]); once the seat process has
//! ended, whatever the outcome, it seals the exact tree it left ([`seal`]). The
//! snapshot is built from a copy of the real index plus every non-ignored
//! change, and a save commits exactly that tree with a compare-and-swap on
//! `HEAD` ([`save_sealed`], [`reconcile`]), so what was checked is what is kept.
//!
//! A resumed run saves a sealed snapshot only while `HEAD` and the tree still
//! match it and the repair's own authority is still valid. Anything else - no
//! record, a writer whose end was never observed, a changed tree, a void
//! authority - is held untouched with one concrete next step: an owner
//! authorization bound to the exact `HEAD` and tree (`magi task control
//! recover-repair`). Holds are recorded once per distinct observation.
use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    git,
    run::{MergeRepairPhase, RunState, RunStatus},
};

/// Save attempts one checkpoint or owner authorization may spend.
pub const MAX_SAVES: u8 = 2;

const NODE: &str = "repair-checkpoint";
const AUTHOR: &str = "magi candidate";
const EMAIL: &str = "magi@localhost";

/// Everything the launcher knows about uncommitted repair work in the winner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRepair {
    /// The writer the launcher started on a clean tree, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Checkpoint>,
    /// Write-ahead record of a save whose ref update may have happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saving: Option<Saving>,
    /// Save attempts spent under the current checkpoint or authorization.
    #[serde(default)]
    pub saves: u8,
    /// Last recorded hold; an identical observation is not reported again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<Hold>,
    /// Owner authorizations, oldest first. Only the last may be pending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authorizations: Vec<Authorization>,
}

impl DirtyRepair {
    /// Nothing recorded at all.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The owner authorization not yet consumed or invalidated.
    pub fn pending_authorization(&self) -> Option<&Authorization> {
        self.authorizations
            .last()
            .filter(|a| a.consumed_at.is_none() && a.invalidated.is_none())
    }

    /// Something a resume has to reconcile before any other landing work.
    pub fn pending(&self) -> bool {
        self.checkpoint.is_some()
            || self.saving.is_some()
            || self.hold.is_some()
            || self.pending_authorization().is_some()
    }
}

/// Which authorized repair launched the writer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provenance {
    /// A land fix round within the run's landing budget.
    Land {
        /// One-based round number.
        round: usize,
    },
    /// A merge repair (owner repair answer or adopted instruction revision).
    MergeRepair {
        /// The repair request's id, `MergeRepair::question`.
        question: String,
    },
}

impl std::fmt::Display for Provenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Land { round } => write!(f, "land fix round {round}"),
            Self::MergeRepair { question } => write!(f, "merge repair {}", short(question)),
        }
    }
}

/// A writer the launcher started on a clean worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The repair that authorized the writer.
    pub provenance: Provenance,
    /// `HEAD` of the clean tree the writer started on.
    pub head: String,
    /// Seat that ran the writer.
    pub seat: String,
    /// When the writer was started.
    pub started_at: Timestamp,
    /// Exact tree the writer left, recorded after its process ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<Snapshot>,
}

/// An exact dirty worktree: `HEAD` plus the tree of index and files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// `HEAD` under the changes.
    pub head: String,
    /// Tree id of the real index plus every non-ignored change.
    pub tree: String,
    /// When it was taken; also the date of the commit that saves it.
    pub at: Timestamp,
}

/// Write-ahead record of one save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saving {
    /// Expected `HEAD` before the save.
    pub parent: String,
    /// Exact tree being saved.
    pub tree: String,
    /// The commit object that carries it.
    pub commit: String,
    /// What authorized the save.
    pub source: Source,
    /// Index tree before changing the ref (absent in older save records).
    #[serde(default)]
    pub index_tree: Option<String>,
}

/// Authority for one save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// The sealed checkpoint of a still-authorized repair.
    Checkpoint {
        /// The repair that wrote the changes.
        provenance: Provenance,
    },
    /// An explicit owner authorization.
    Owner {
        /// Its `actor/request` key.
        request: String,
    },
}

/// Why recovery is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    /// Dirty tree with no launcher checkpoint.
    Unrecorded,
    /// The writer's end was never observed.
    Unsealed,
    /// The tree or `HEAD` differs from the sealed snapshot.
    Changed,
    /// The repair's own authority is no longer valid.
    Unauthorized,
    /// An owner authorization no longer matches the worktree.
    AuthorizationStale,
    /// The worktree cannot be saved exactly as it is.
    Unpreservable,
    /// A save attempt failed; the changes are kept.
    SaveFailed,
    /// Every save attempt failed.
    Exhausted,
}

/// A recorded hold; equality is the "unchanged observation" test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    /// Why.
    pub reason: HoldReason,
    /// Observed `HEAD`.
    pub head: String,
    /// Observed snapshot tree, when one could be built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// The one next step, as recorded in the run events.
    pub message: String,
}

/// An owner authorization to save one exact snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorization {
    /// `actor/request` key of the control that granted it.
    pub request: String,
    /// Owning task.
    pub task: String,
    /// Exact `HEAD` under the changes.
    pub head: String,
    /// Exact snapshot tree.
    pub tree: String,
    /// Published PR head the save will be leased against.
    pub pr_head: String,
    /// When it was granted; also the date of the commit that saves it.
    pub at: Timestamp,
    /// When the save consumed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_at: Option<Timestamp>,
    /// Why it was voided without a save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidated: Option<String>,
}

/// What the worktree looks like right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    /// Nothing uncommitted.
    Clean {
        /// `HEAD`.
        head: String,
    },
    /// Uncommitted changes that can be saved exactly.
    Dirty(Live),
    /// Uncommitted changes that cannot be saved exactly as they are.
    Blocked {
        /// `HEAD`.
        head: String,
        /// What is in the way.
        why: String,
        /// What a person does about it.
        step: String,
    },
}

/// A saveable dirty worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    /// `HEAD`.
    pub head: String,
    /// Snapshot tree.
    pub tree: String,
    /// Paths that differ from `HEAD`.
    pub files: Vec<String>,
}

/// What [`reconcile`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciled {
    /// Nothing uncommitted and nothing pending.
    Clean,
    /// The changes are committed as this head; verification and merge
    /// approval have to start over.
    Saved {
        /// The new `HEAD`.
        head: String,
    },
    /// Nothing was changed; the run is blocked with one next step.
    Held,
}

/// Observe `wt` without touching its index or files.
pub async fn observe(wt: &Path) -> Result<Observed> {
    let head = git::rev_parse(wt, "HEAD").await?;
    if git::is_clean(wt).await? {
        return Ok(Observed::Clean { head });
    }
    let blocked = |why: String, step: String| {
        Ok(Observed::Blocked {
            head: head.clone(),
            why,
            step,
        })
    };
    let markers = [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "index.lock",
    ];
    let mut args = vec!["rev-parse", "--path-format=absolute"];
    for m in &markers {
        args.extend(["--git-path", m]);
    }
    let paths = git::git(wt, &args).await?;
    for (marker, path) in markers.iter().zip(paths.lines()) {
        if Path::new(path.trim()).exists() {
            return if *marker == "index.lock" {
                blocked(
                    "the worktree's Git index is locked (`index.lock`)".into(),
                    format!(
                        "make sure no Git process is running in {} and remove the stale `index.lock`",
                        wt.display()
                    ),
                )
            } else {
                blocked(
                    format!("a Git merge, rebase, cherry-pick or revert is in progress ({marker})"),
                    format!("finish or abort it in {}", wt.display()),
                )
            };
        }
    }
    let unmerged = git::unmerged_paths(wt).await?;
    if !unmerged.is_empty() {
        return blocked(
            format!("the index has unresolved conflicts ({})", list(&unmerged)),
            format!("resolve them in {}", wt.display()),
        );
    }
    let tree = snapshot_tree(wt).await?;
    let files: Vec<String> = git::git(wt, &["diff-tree", "-r", "--name-only", "-z", &head, &tree])
        .await?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    let untracked = nul_list(wt, &["ls-files", "-z", "--others", "--exclude-standard"]).await?;
    let tracked = nul_list(wt, &["ls-files", "-z"]).await?;
    let stray: Vec<String> = git::stray_lockfiles(&untracked, &tracked)
        .into_iter()
        .map(|s| s.path)
        .collect();
    let products: Vec<String> = crate::worktree_setup::withheld_paths(wt)
        .await
        .into_iter()
        .filter(|p| files.contains(p))
        .collect();
    let withheld: Vec<String> = stray.into_iter().chain(products).collect();
    if !withheld.is_empty() {
        return blocked(
            format!(
                "the changes include files magi never commits (stray lockfiles or setup products: {})",
                list(&withheld)
            ),
            format!(
                "delete those files or commit them yourself in {}",
                wt.display()
            ),
        );
    }
    Ok(Observed::Dirty(Live { head, tree, files }))
}

/// Tree id of a copy of the real index after `git add -A`.
async fn snapshot_tree(wt: &Path) -> Result<String> {
    let nanos = Timestamp::now().as_nanosecond();
    let paths = git::git(
        wt,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index",
            "--git-path",
            &format!("magi-snapshot-{}-{nanos}", std::process::id()),
        ],
    )
    .await?;
    let mut lines = paths.lines();
    let index = std::path::PathBuf::from(lines.next().context("no index path")?.trim());
    let temp = std::path::PathBuf::from(lines.next().context("no snapshot path")?.trim());
    let result = async {
        let temp_str = temp.to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE", temp_str.as_str())];
        if index.exists() {
            std::fs::copy(&index, &temp).context("copy the index for a snapshot")?;
        } else {
            run_env(wt, &["read-tree", "HEAD"], &env).await?;
        }
        run_env(wt, &["add", "-A"], &env).await?;
        run_env(wt, &["write-tree"], &env).await
    }
    .await;
    let _ = std::fs::remove_file(&temp);
    result
}

async fn run_env(wt: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let out = git::git_env(wt, args, env).await?;
    ensure!(
        out.ok(),
        "git {} failed: {}",
        args.join(" "),
        out.stderr.trim()
    );
    Ok(out.stdout.trim().to_owned())
}

async fn nul_list(wt: &Path, args: &[&str]) -> Result<Vec<String>> {
    Ok(git::git(wt, args)
        .await?
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Record the writer about to start in `wt`. A dirty tree records nothing:
/// changes that predate the writer are not its own.
pub async fn begin(
    state: &mut RunState,
    wt: &Path,
    provenance: Provenance,
    seat: &str,
) -> Result<()> {
    let Observed::Clean { head } = observe(wt).await? else {
        return Ok(());
    };
    let dirty = &mut state.dirty_repair;
    dirty.checkpoint = Some(Checkpoint {
        provenance,
        head,
        seat: seat.to_owned(),
        started_at: Timestamp::now(),
        sealed: None,
    });
    dirty.saving = None;
    dirty.saves = 0;
    dirty.hold = None;
    state.save()
}

/// After the writer's process ended: seal exactly what it left, or drop the
/// checkpoint when it left nothing uncommitted. Changes on a `HEAD` that does
/// not descend from the start stay unsealed and therefore unproven.
pub async fn seal(state: &mut RunState, wt: &Path) -> Result<()> {
    let Some(start) = state
        .dirty_repair
        .checkpoint
        .as_ref()
        .filter(|c| c.sealed.is_none())
        .map(|c| c.head.clone())
    else {
        return Ok(());
    };
    match observe(wt).await? {
        Observed::Clean { .. } => state.dirty_repair.checkpoint = None,
        Observed::Dirty(live) if git::is_ancestor(wt, &start, &live.head).await => {
            if let Some(c) = state.dirty_repair.checkpoint.as_mut() {
                c.sealed = Some(Snapshot {
                    head: live.head,
                    tree: live.tree,
                    at: Timestamp::now(),
                });
            }
        }
        Observed::Dirty(_) | Observed::Blocked { .. } => {}
    }
    state.save()
}

/// What a save attempt ended with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Saved {
    /// Committed as this head and the worktree is clean.
    Committed(String),
    /// Nothing saveable: the sealed snapshot no longer matches, or the tree
    /// holds files magi never commits. Nothing was changed.
    NotSaveable,
    /// The attempt failed; the changes are kept.
    Failed(String),
}

/// Save the sealed snapshot of the writer that just ended, when the tree is
/// still exactly that snapshot, with `message`. The caller holds the
/// repository lease.
pub async fn save_sealed(state: &mut RunState, wt: &Path, message: &str) -> Result<Saved> {
    let Some((provenance, sealed)) = state
        .dirty_repair
        .checkpoint
        .as_ref()
        .and_then(|c| Some((c.provenance.clone(), c.sealed.clone()?)))
    else {
        return Ok(Saved::NotSaveable);
    };
    match observe(wt).await? {
        Observed::Dirty(live) if live.head == sealed.head && live.tree == sealed.tree => {
            save(
                state,
                wt,
                &sealed,
                Source::Checkpoint { provenance },
                message,
                false,
            )
            .await
        }
        _ => Ok(Saved::NotSaveable),
    }
}

async fn save(
    state: &mut RunState,
    wt: &Path,
    snapshot: &Snapshot,
    source: Source,
    message: &str,
    recovering: bool,
) -> Result<Saved> {
    state.dirty_repair.saves += 1;
    state.save()?;
    let date = format!("{} +0000", snapshot.at.as_second());
    let env = [
        ("GIT_AUTHOR_NAME", AUTHOR),
        ("GIT_AUTHOR_EMAIL", EMAIL),
        ("GIT_COMMITTER_NAME", AUTHOR),
        ("GIT_COMMITTER_EMAIL", EMAIL),
        ("GIT_AUTHOR_DATE", date.as_str()),
        ("GIT_COMMITTER_DATE", date.as_str()),
    ];
    let out = git::git_env(
        wt,
        &[
            "commit-tree",
            "--no-gpg-sign",
            &snapshot.tree,
            "-p",
            &snapshot.head,
            "-m",
            message,
        ],
        &env,
    )
    .await?;
    if !out.ok() {
        return Ok(Saved::Failed(format!("commit-tree failed: {}", out.stderr)));
    }
    state.dirty_repair.saving = Some(Saving {
        parent: snapshot.head.clone(),
        tree: snapshot.tree.clone(),
        commit: out.stdout.trim().to_owned(),
        source,
        index_tree: Some(git::git(wt, &["write-tree"]).await?),
    });
    state.save()?;
    finish(state, wt, recovering).await
}

/// Complete the recorded save: move `HEAD` only from its expected parent and
/// only while the tree is still the recorded one, then align the index and
/// confirm the worktree is clean before anything is cleared.
async fn finish(state: &mut RunState, wt: &Path, recovering: bool) -> Result<Saved> {
    let saving = state
        .dirty_repair
        .saving
        .clone()
        .context("no save in progress")?;
    let head = git::rev_parse(wt, "HEAD").await?;
    if head == saving.parent {
        let authorized = match &saving.source {
            Source::Checkpoint { provenance } => authority(state, provenance).is_ok(),
            Source::Owner { request } => {
                state.dirty_repair.pending_authorization().is_some_and(|a| {
                    &a.request == request
                        && a.head == saving.parent
                        && a.tree == saving.tree
                        && state.pr_pushed_head.as_deref() == Some(a.pr_head.as_str())
                })
            }
        };
        if !authorized {
            state.dirty_repair.saving = None;
            state.save()?;
            return Ok(Saved::NotSaveable);
        }
        match observe(wt).await? {
            Observed::Dirty(live) if live.tree == saving.tree => {}
            _ => {
                state.dirty_repair.saving = None;
                state.save()?;
                return Ok(Saved::NotSaveable);
            }
        }
        if saving.index_tree.as_deref() != Some(git::git(wt, &["write-tree"]).await?.as_str()) {
            return Ok(Saved::Failed(
                "the staged changes differ from the recorded save; inspect the retained index"
                    .into(),
            ));
        }
        let moved = git::git_raw(
            wt,
            &[
                "update-ref",
                "-m",
                "magi: preserve repair",
                "HEAD",
                &saving.commit,
                &saving.parent,
            ],
        )
        .await?;
        if !moved.ok() {
            return Ok(Saved::Failed(format!(
                "update-ref failed: {}",
                moved.stderr
            )));
        }
    } else if head != saving.commit {
        return Ok(Saved::Failed(
            "HEAD changed during the recorded save; inspect the retained branch".into(),
        ));
    }
    // A ref update does not update the index. Only align the exact index
    // we recorded, or one already aligned by an earlier attempt.
    let index = git::git(wt, &["write-tree"]).await?;
    if (index != saving.tree && saving.index_tree.as_deref() != Some(index.as_str()))
        || snapshot_tree(wt).await? != saving.tree
    {
        return Ok(Saved::Failed(
            "the index or files changed during the save; inspect the retained worktree".into(),
        ));
    }
    let reset = git::git_raw(wt, &["reset", "-q"]).await?;
    if !reset.ok() {
        return Ok(Saved::Failed(format!(
            "aligning the index failed: {}",
            reset.stderr
        )));
    }
    let tree = git::rev_parse(wt, "HEAD^{tree}").await?;
    let parent = git::rev_parse(wt, "HEAD^").await?;
    if tree != saving.tree || parent != saving.parent || !git::is_clean(wt).await? {
        return Ok(Saved::Failed(
            "the worktree is not clean after the save".into(),
        ));
    }
    let dirty = &mut state.dirty_repair;
    if let Source::Owner { request } = &saving.source
        && let Some(auth) = dirty
            .authorizations
            .iter_mut()
            .rev()
            .find(|a| &a.request == request)
    {
        auth.consumed_at.get_or_insert_with(Timestamp::now);
    }
    if !recovering {
        dirty.checkpoint = None;
        dirty.saving = None;
    }
    dirty.saves = 0;
    dirty.hold = None;
    state.save()?;
    Ok(Saved::Committed(saving.commit))
}

/// A resumed save replaced the head every earlier verification and approval
/// describe; the graph must durably enter a fresh review before clearing it.
fn recovered(state: &mut RunState, head: String) -> Result<Reconciled> {
    state.land_approval = None;
    state.land_armed_head = None;
    state.land_sync_pending = true;
    let message = format!(
        "saved the retained repair changes as {}; fresh review, E2E, gate and merge approval are required before publication",
        short(&head)
    );
    if !state
        .events
        .iter()
        .any(|e| e.node == NODE && e.message == message)
    {
        state.event(NODE, message);
    }
    state.save()?;
    Ok(Reconciled::Saved { head })
}

/// Resume-time reconciliation of uncommitted work in the winner. The caller
/// holds the repository lease and owns the run's driver claim.
pub async fn reconcile(state: &mut RunState) -> Result<Reconciled> {
    let wt = state
        .winner()
        .context("repair recovery needs a winning branch")?
        .worktree
        .clone();
    if state.dirty_repair.saving.is_some() {
        match finish(state, &wt, true).await? {
            Saved::Committed(head) => return recovered(state, head),
            Saved::Failed(why) => return failed(state, &wt, why).await,
            Saved::NotSaveable => {}
        }
    }
    let live = match observe(&wt).await? {
        Observed::Clean { .. } => {
            let dirty = &mut state.dirty_repair;
            if dirty.pending() {
                dirty.checkpoint = None;
                dirty.hold = None;
                dirty.saves = 0;
                invalidate(dirty, "the worktree has no uncommitted changes");
                state.save()?;
            }
            return Ok(Reconciled::Clean);
        }
        Observed::Blocked { head, why, step } => {
            let message = format!(
                "{why} in the retained repair worktree; nothing was changed. Next: {step}, then resume the run (`magi task control resume {}`)",
                state.id
            );
            return hold(state, HoldReason::Unpreservable, head, None, message);
        }
        Observed::Dirty(live) => live,
    };
    let now = Snapshot {
        head: live.head.clone(),
        tree: live.tree.clone(),
        at: Timestamp::now(),
    };
    if let Some(auth) = state.dirty_repair.pending_authorization().cloned() {
        if auth.head != live.head
            || auth.tree != live.tree
            || state.pr_pushed_head.as_deref() != Some(auth.pr_head.as_str())
        {
            let why = format!(
                "owner authorization {} was bound to tree {} on {} (PR head {}), but the worktree now holds tree {} on {} (PR head {})",
                auth.request,
                short(&auth.tree),
                short(&auth.head),
                short(&auth.pr_head),
                short(&live.tree),
                short(&live.head),
                short(state.pr_pushed_head.as_deref().unwrap_or("none"))
            );
            invalidate(&mut state.dirty_repair, &why);
            let message = format!(
                "{why}; the authorization is void and nothing was changed. {}",
                owner_step(state, &live)
            );
            return hold(
                state,
                HoldReason::AuthorizationStale,
                live.head,
                Some(live.tree),
                message,
            );
        }
        if state.dirty_repair.saves >= MAX_SAVES {
            return exhausted(state, &live);
        }
        let snapshot = Snapshot { at: auth.at, ..now };
        let message = format!("magi: preserve owner-authorized repair ({})", auth.request);
        let outcome = save(
            state,
            &wt,
            &snapshot,
            Source::Owner {
                request: auth.request.clone(),
            },
            &message,
            true,
        )
        .await?;
        return settle(state, &wt, &live, outcome).await;
    }
    let files = format!("{} file(s): {}", live.files.len(), list(&live.files));
    let Some(checkpoint) = state.dirty_repair.checkpoint.clone() else {
        let message = format!(
            "the retained repair worktree has uncommitted changes on {} that magi holds no launcher checkpoint for, so their origin is unknown; nothing was changed ({files}). {}",
            short(&live.head),
            owner_step(state, &live)
        );
        return hold(
            state,
            HoldReason::Unrecorded,
            live.head,
            Some(live.tree),
            message,
        );
    };
    let Some(sealed) = checkpoint.sealed.clone() else {
        let message = format!(
            "the {} writer started on {} but magi never observed its end, so the uncommitted changes are not proven to be its own; nothing was changed ({files}). {}",
            checkpoint.provenance,
            short(&checkpoint.head),
            owner_step(state, &live)
        );
        return hold(
            state,
            HoldReason::Unsealed,
            live.head,
            Some(live.tree),
            message,
        );
    };
    if sealed.head != live.head || sealed.tree != live.tree {
        let message = format!(
            "the uncommitted changes differ from the snapshot magi sealed when the {} writer ended (sealed tree {} on {}, now tree {} on {}), so they may include foreign edits; nothing was changed. {}",
            checkpoint.provenance,
            short(&sealed.tree),
            short(&sealed.head),
            short(&live.tree),
            short(&live.head),
            owner_step(state, &live)
        );
        return hold(
            state,
            HoldReason::Changed,
            live.head,
            Some(live.tree),
            message,
        );
    }
    if let Err(why) = authority(state, &checkpoint.provenance) {
        let message = format!(
            "the {} that wrote the sealed changes is no longer authorized ({why}), so magi does not save them on its own; nothing was changed. {}",
            checkpoint.provenance,
            owner_step(state, &live)
        );
        return hold(
            state,
            HoldReason::Unauthorized,
            live.head,
            Some(live.tree),
            message,
        );
    }
    if state.dirty_repair.saves >= MAX_SAVES {
        return exhausted(state, &live);
    }
    let message = format!(
        "magi: preserve interrupted repair ({})",
        checkpoint.provenance
    );
    let outcome = save(
        state,
        &wt,
        &sealed,
        Source::Checkpoint {
            provenance: checkpoint.provenance,
        },
        &message,
        true,
    )
    .await?;
    settle(state, &wt, &live, outcome).await
}

async fn settle(
    state: &mut RunState,
    wt: &Path,
    live: &Live,
    outcome: Saved,
) -> Result<Reconciled> {
    match outcome {
        Saved::Committed(head) => recovered(state, head),
        Saved::Failed(why) => failed(state, wt, why).await,
        Saved::NotSaveable => {
            let message = format!(
                "the retained repair worktree changed while magi was saving it; nothing more was changed. {}",
                owner_step(state, live)
            );
            hold(
                state,
                HoldReason::Changed,
                live.head.clone(),
                Some(live.tree.clone()),
                message,
            )
        }
    }
}

async fn failed(state: &mut RunState, wt: &Path, why: String) -> Result<Reconciled> {
    let observed = observe(wt).await.ok();
    let (head, tree) = match &observed {
        Some(Observed::Dirty(live)) => (live.head.clone(), Some(live.tree.clone())),
        Some(Observed::Clean { head } | Observed::Blocked { head, .. }) => (head.clone(), None),
        None => (String::new(), None),
    };
    if state.dirty_repair.saves >= MAX_SAVES
        && let Some(Observed::Dirty(live)) = &observed
    {
        return exhausted(state, live);
    }
    let message = format!(
        "saving the retained repair changes failed: {why}; the changes are kept. Next: fix the cause, then resume the run (`magi task control resume {}`)",
        state.id
    );
    hold(state, HoldReason::SaveFailed, head, tree, message)
}

fn exhausted(state: &mut RunState, live: &Live) -> Result<Reconciled> {
    let message = format!(
        "saving the retained repair changes failed {MAX_SAVES} times; the changes are kept. After fixing the cause, {}",
        owner_step(state, live).trim_start_matches("Next: ")
    );
    hold(
        state,
        HoldReason::Exhausted,
        live.head.clone(),
        Some(live.tree.clone()),
        message,
    )
}

/// Record `reason` once per distinct observation and block the run.
fn hold(
    state: &mut RunState,
    reason: HoldReason,
    head: String,
    tree: Option<String>,
    message: String,
) -> Result<Reconciled> {
    let record = Hold {
        reason,
        head,
        tree,
        message: message.clone(),
    };
    let repeated = state.dirty_repair.hold.as_ref() == Some(&record)
        && state.events.last().is_some_and(|e| e.message == message);
    state.dirty_repair.hold = Some(record);
    state.status = RunStatus::Blocked;
    if !repeated {
        state.event(NODE, message);
    }
    state.save()?;
    Ok(Reconciled::Held)
}

fn invalidate(dirty: &mut DirtyRepair, why: &str) {
    if let Some(auth) = dirty
        .authorizations
        .last_mut()
        .filter(|a| a.consumed_at.is_none() && a.invalidated.is_none())
    {
        auth.invalidated = Some(why.to_owned());
    }
}

fn owner_step(state: &RunState, live: &Live) -> String {
    format!(
        "Next: once the owner confirms these changes belong to the repair, run `{}`",
        command(&state.id, &live.head, &live.tree)
    )
}

/// The owner control that authorizes saving one exact snapshot.
pub fn command(run: &str, head: &str, tree: &str) -> String {
    format!(
        "magi task control recover-repair {run} --request <unique-id> --head {head} --tree {tree}"
    )
}

/// Whether the repair that launched the writer still authorizes saving it.
pub(crate) fn authority(state: &RunState, provenance: &Provenance) -> Result<(), String> {
    crate::pr_head::ensure_owner(state).map_err(|e| format!("{e:#}"))?;
    if state.pr.as_ref().is_none_or(|pr| pr.state != "open") {
        return Err("the run's pull request is not recorded as open".into());
    }
    match provenance {
        Provenance::Land { .. } => Ok(()),
        Provenance::MergeRepair { question } => {
            let request = state
                .merge_repairs
                .last()
                .filter(|r| &r.question == question)
                .ok_or("a newer repair request replaced it")?;
            if !matches!(
                request.phase,
                MergeRepairPhase::Fixing | MergeRepairPhase::Failed
            ) {
                return Err("the repair request is no longer in progress".into());
            }
            if state
                .unfinished_instruction_revision()
                .is_some_and(|revision| &revision.repair == question)
            {
                return Ok(());
            }
            let q = crate::ask::Questions::open()
                .get_for_effects(question)
                .map_err(|e| format!("the repair answer is unreadable: {e:#}"))?;
            if q.run == state.id
                && q.node == crate::land::APPROVAL_NODE
                && q.status == crate::ask::QuestionStatus::Answered
                && crate::land::approval(q.resolution().as_deref()) == crate::land::Approval::Repair
            {
                Ok(())
            } else {
                Err("the owner's repair answer is no longer an answered repair request".into())
            }
        }
    }
}

/// Wake evidence for a held recovery: the record plus the live snapshot, so
/// an unchanged worktree is no news and an operator's change or a new
/// authorization is.
pub(crate) async fn wake_facts(record: &serde_json::Value, wt: Option<&Path>) -> serde_json::Value {
    if record.is_null() {
        return serde_json::Value::Null;
    }
    let live = match (record.get("hold"), wt) {
        (Some(hold), Some(wt)) if !hold.is_null() => match observe(wt).await {
            Ok(Observed::Clean { head }) => serde_json::json!({"clean": true, "head": head}),
            Ok(Observed::Dirty(live)) => serde_json::json!({"head": live.head, "tree": live.tree}),
            Ok(Observed::Blocked { head, why, .. }) => {
                serde_json::json!({"head": head, "blocked": why})
            }
            Err(e) => serde_json::json!({"unavailable": format!("{e:#}")}),
        },
        _ => serde_json::Value::Null,
    };
    serde_json::json!({"record": record, "live": live})
}

fn list(paths: &[String]) -> String {
    const SHOWN: usize = 8;
    let mut out = paths
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > SHOWN {
        out.push_str(&format!(", and {} more", paths.len() - SHOWN));
    }
    out
}

fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

impl RunState {
    /// Uncommitted repair work or an authorization a resume must reconcile.
    pub(crate) fn dirty_repair_pending(&self) -> bool {
        self.dirty_repair.pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{Candidate, PrRecord, Tally};
    use std::collections::BTreeMap;

    async fn g(repo: &Path, args: &[&str]) -> String {
        git::git(repo, args).await.unwrap()
    }

    /// A landing run whose winner is a clean checkout on `winner`.
    async fn fixture() -> (tempfile::TempDir, RunState) {
        crate::run::pin_test_home();
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        g(&repo, &["init", "-q", "-b", "main"]).await;
        g(&repo, &["config", "user.name", "Test"]).await;
        g(&repo, &["config", "user.email", "test@example.test"]).await;
        g(&repo, &["config", "core.autocrlf", "false"]).await;
        std::fs::write(repo.join(".gitignore"), "secret.txt\n").unwrap();
        std::fs::write(repo.join("change"), "base").unwrap();
        g(&repo, &["add", "."]).await;
        g(&repo, &["commit", "-q", "-m", "base"]).await;
        g(&repo, &["checkout", "-q", "-b", "winner"]).await;
        let head = git::rev_parse(&repo, "HEAD").await.unwrap();
        let mut state = RunState::new(
            repo.clone(),
            "main".into(),
            head.clone(),
            "repair the landing".into(),
            crate::config::Config::default(),
        );
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos() % 1_000_000);
        state.id = format!(
            "20261205-{nanos:06}-{:04x}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 0x10000
        );
        state.candidates = vec![Candidate {
            index: 0,
            label: 'A',
            agent: "fixture".into(),
            branch: "winner".into(),
            worktree: repo,
            summary: String::new(),
            stat: String::new(),
            files: 1,
            commits: 1,
            empty: false,
            failed: None,
            verified_noop: None,
            duration_ms: 0,
            folded: false,
        }];
        state.tally = Some(Tally {
            first_choice: BTreeMap::from([('A', 1)]),
            borda: BTreeMap::new(),
            winner: 'A',
            rankings: 1,
            unanimous_initial: true,
            deliberated: false,
            changed_votes: 0,
            unanimous_final: true,
            tie_break: None,
            judges: 1,
            present: 1,
            quorum: 1,
            met_quorum: true,
            uncontested: None,
        });
        state.pr = Some(PrRecord {
            url: "https://github.com/example/repo/pull/42".into(),
            number: 42,
            state: "open".into(),
            checks: "red".into(),
            round: 1,
            rounds: 4,
            red_at_merge: Vec::new(),
        });
        state.pr_pushed_head = Some(head.clone());
        state.gate_ran = true;
        state.gate_head = Some(head);
        state.status = RunStatus::Landing;
        state.save().unwrap();
        (tmp, state)
    }

    fn wt(state: &RunState) -> std::path::PathBuf {
        state.winner().unwrap().worktree.clone()
    }

    /// The writer's work: a tracked edit, a staged new file, an untracked
    /// file, and a file only the real index tracks (force-added, ignored).
    async fn write_repair(wt: &Path) {
        std::fs::write(wt.join("change"), "repaired").unwrap();
        std::fs::write(wt.join("staged.txt"), "staged").unwrap();
        g(wt, &["add", "staged.txt"]).await;
        std::fs::write(wt.join("untracked.txt"), "new").unwrap();
        std::fs::write(wt.join("secret.txt"), "force-added").unwrap();
        g(wt, &["add", "-f", "secret.txt"]).await;
    }

    async fn sealed_land_repair() -> (tempfile::TempDir, RunState, String) {
        let (tmp, mut state) = fixture().await;
        let wt = wt(&state);
        let head = git::rev_parse(&wt, "HEAD").await.unwrap();
        begin(&mut state, &wt, Provenance::Land { round: 1 }, "fix")
            .await
            .unwrap();
        write_repair(&wt).await;
        seal(&mut state, &wt).await.unwrap();
        (tmp, state, head)
    }

    fn holds(state: &RunState) -> usize {
        state.events.iter().filter(|e| e.node == NODE).count()
    }

    #[tokio::test]
    async fn a_sealed_repair_is_saved_exactly_and_a_restart_does_not_commit_twice() {
        let (_tmp, mut state, head) = sealed_land_repair().await;
        let wt = wt(&state);
        let sealed = state
            .dirty_repair
            .checkpoint
            .clone()
            .unwrap()
            .sealed
            .unwrap();
        // Sealing reads a copy of the index: nothing was staged or moved.
        assert!(
            git::git_raw(&wt, &["diff", "--cached", "--quiet", "--", "change"])
                .await
                .unwrap()
                .ok()
        );
        assert_eq!(sealed.head, head);
        let record = state.dirty_repair.clone();
        state.land_approval = Some(crate::run::LandApproval {
            question: "old".into(),
            head: head.clone(),
        });

        let Reconciled::Saved { head: saved } = reconcile(&mut state).await.unwrap() else {
            panic!("{:?}", state.events);
        };
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), saved);
        assert_eq!(git::rev_parse(&wt, "HEAD^").await.unwrap(), head);
        assert_eq!(
            git::rev_parse(&wt, "HEAD^{tree}").await.unwrap(),
            sealed.tree
        );
        assert_eq!(g(&wt, &["show", "HEAD:secret.txt"]).await, "force-added");
        assert_eq!(g(&wt, &["show", "HEAD:untracked.txt"]).await, "new");
        assert!(git::is_clean(&wt).await.unwrap());
        assert!(state.dirty_repair.saving.is_some());
        assert!(state.land_approval.is_none() && state.land_sync_pending);
        assert_eq!(
            g(&wt, &["log", "-1", "--format=%an <%ae>"]).await,
            "magi candidate <magi@localhost>"
        );

        // A restart after the ref moved but before the record was cleared
        // finishes the same save instead of committing again.
        let commit = saved.clone();
        state.dirty_repair = record.clone();
        state.dirty_repair.saving = Some(Saving {
            parent: head.clone(),
            tree: sealed.tree.clone(),
            commit: commit.clone(),
            source: Source::Checkpoint {
                provenance: Provenance::Land { round: 1 },
            },
            index_tree: Some(sealed.tree.clone()),
        });
        assert_eq!(
            reconcile(&mut state).await.unwrap(),
            Reconciled::Saved {
                head: commit.clone()
            }
        );
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), commit);

        // A restart before the ref moved moves it to the recorded commit.
        g(&wt, &["reset", "-q", &head]).await;
        // The force-added file lives only in the index; restore that too.
        g(&wt, &["add", "-f", "secret.txt"]).await;
        state.dirty_repair = record;
        state.dirty_repair.saving = Some(Saving {
            parent: head.clone(),
            tree: sealed.tree.clone(),
            commit: commit.clone(),
            source: Source::Checkpoint {
                provenance: Provenance::Land { round: 1 },
            },
            index_tree: Some(g(&wt, &["write-tree"]).await),
        });
        assert_eq!(
            reconcile(&mut state).await.unwrap(),
            Reconciled::Saved {
                head: commit.clone()
            }
        );
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), commit);
        assert!(git::is_clean(&wt).await.unwrap());
    }

    #[tokio::test]
    async fn pending_save_rechecks_owner_authority_before_ref_update() {
        let (_tmp, mut state, head) = sealed_land_repair().await;
        let wt = wt(&state);
        let tree = state
            .dirty_repair
            .checkpoint
            .take()
            .unwrap()
            .sealed
            .unwrap()
            .tree;
        state.dirty_repair.authorizations.push(Authorization {
            request: "cli/save".into(),
            task: "task".into(),
            head: head.clone(),
            tree: tree.clone(),
            pr_head: head.clone(),
            at: Timestamp::now(),
            consumed_at: None,
            invalidated: None,
        });
        let lock = wt.join(".git/refs/heads/winner.lock");
        std::fs::write(&lock, "").unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert!(state.dirty_repair.saving.is_some());
        invalidate(&mut state.dirty_repair, "authorization withdrawn");
        std::fs::remove_file(lock).unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(g(&wt, &["rev-parse", "HEAD"]).await, head);
        assert!(!git::is_clean(&wt).await.unwrap());
    }

    #[tokio::test]
    async fn restart_after_ref_update_preserves_later_staged_content() {
        let (_tmp, mut state, _) = sealed_land_repair().await;
        let wt = wt(&state);
        let lock = wt.join(".git/refs/heads/winner.lock");
        std::fs::write(&lock, "").unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        std::fs::remove_file(lock).unwrap();
        let saving = state.dirty_repair.saving.clone().unwrap();
        g(&wt, &["update-ref", "HEAD", &saving.commit, &saving.parent]).await;
        std::fs::write(wt.join("change"), "foreign staged").unwrap();
        g(&wt, &["add", "change"]).await;
        std::fs::write(wt.join("change"), "repaired").unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(g(&wt, &["show", ":change"]).await, "foreign staged");
        assert_eq!(g(&wt, &["rev-parse", "HEAD"]).await, saving.commit);
        assert!(state.dirty_repair.saving.is_some());
    }

    #[tokio::test]
    async fn an_unrecorded_dirty_tree_is_held_once_with_one_owner_step() {
        let (_tmp, mut state) = fixture().await;
        let wt = wt(&state);
        let head = git::rev_parse(&wt, "HEAD").await.unwrap();
        write_repair(&wt).await;
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        let hold = state.dirty_repair.hold.clone().unwrap();
        assert_eq!(hold.reason, HoldReason::Unrecorded);
        let tree = hold.tree.clone().unwrap();
        assert!(
            hold.message.contains(&command(&state.id, &head, &tree)),
            "{}",
            hold.message
        );
        assert_eq!(state.status, RunStatus::Blocked);
        assert_eq!(state.events.last().unwrap().message, hold.message);
        // Nothing was touched.
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), head);
        assert_eq!(
            std::fs::read_to_string(wt.join("change")).unwrap(),
            "repaired"
        );
        assert!(wt.join("untracked.txt").exists());

        // The same observation is not reported again.
        let reported = holds(&state);
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(holds(&state), reported);
        // A changed worktree is news.
        std::fs::write(wt.join("more.txt"), "more").unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(holds(&state), reported + 1);
        assert_ne!(
            state.dirty_repair.hold.as_ref().unwrap().tree.as_ref(),
            Some(&tree)
        );
    }

    #[tokio::test]
    async fn foreign_edits_moved_heads_and_unobserved_ends_are_left_untouched() {
        // An edit after the seal.
        let (_tmp, mut state, head) = sealed_land_repair().await;
        let wt = wt(&state);
        std::fs::write(wt.join("foreign.txt"), "someone else").unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(
            state.dirty_repair.hold.as_ref().unwrap().reason,
            HoldReason::Changed
        );
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), head);
        assert!(wt.join("foreign.txt").exists());

        // A commit after the seal.
        std::fs::remove_file(wt.join("foreign.txt")).unwrap();
        g(&wt, &["commit", "-q", "-m", "foreign", "--", "staged.txt"]).await;
        let moved = git::rev_parse(&wt, "HEAD").await.unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(
            state.dirty_repair.hold.as_ref().unwrap().reason,
            HoldReason::Changed
        );
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), moved);

        // A writer whose end was never observed.
        let (_tmp, mut state) = fixture().await;
        let wt = super::tests::wt(&state);
        begin(&mut state, &wt, Provenance::Land { round: 1 }, "fix")
            .await
            .unwrap();
        write_repair(&wt).await;
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        let hold = state.dirty_repair.hold.as_ref().unwrap();
        assert_eq!(hold.reason, HoldReason::Unsealed);
        assert!(hold.message.contains("recover-repair"));
        assert!(!git::is_clean(&wt).await.unwrap());
    }

    #[tokio::test]
    async fn an_owner_authorization_saves_only_its_exact_snapshot_once() {
        let (_tmp, mut state) = fixture().await;
        let wt = wt(&state);
        let head = git::rev_parse(&wt, "HEAD").await.unwrap();
        write_repair(&wt).await;
        reconcile(&mut state).await.unwrap();
        let tree = state.dirty_repair.hold.clone().unwrap().tree.unwrap();
        let authorize = |state: &mut RunState, request: &str, tree: &str| {
            state.dirty_repair.authorizations.push(Authorization {
                request: request.into(),
                task: "task".into(),
                head: head.clone(),
                tree: tree.into(),
                pr_head: head.clone(),
                at: Timestamp::now(),
                consumed_at: None,
                invalidated: None,
            });
        };

        // Bound to another snapshot: void, never replayed, nothing changed.
        authorize(&mut state, "cli/stale", &"0".repeat(40));
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(
            state.dirty_repair.hold.as_ref().unwrap().reason,
            HoldReason::AuthorizationStale
        );
        assert!(state.dirty_repair.authorizations[0].invalidated.is_some());
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), head);
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(
            state.dirty_repair.hold.as_ref().unwrap().reason,
            HoldReason::Unrecorded
        );

        // Bound to the exact snapshot: saved and consumed.
        authorize(&mut state, "cli/exact", &tree);
        let Reconciled::Saved { head: saved } = reconcile(&mut state).await.unwrap() else {
            panic!("{:?}", state.events);
        };
        assert_eq!(git::rev_parse(&wt, "HEAD^").await.unwrap(), head);
        assert_eq!(git::rev_parse(&wt, "HEAD^{tree}").await.unwrap(), tree);
        assert!(state.dirty_repair.authorizations[1].consumed_at.is_some());
        assert!(state.dirty_repair.pending_authorization().is_none());
        assert_eq!(
            reconcile(&mut state).await.unwrap(),
            Reconciled::Saved {
                head: saved.clone()
            }
        );
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), saved);
    }

    #[tokio::test]
    async fn a_merge_repair_checkpoint_needs_its_live_authority() {
        use crate::ask::{Answer, Question, Questions};
        let (_tmp, mut state, head) = sealed_land_repair().await;
        let mut q = Question::new(
            state.id.clone(),
            crate::land::APPROVAL_NODE.into(),
            "owner".into(),
            "repair?".into(),
            String::new(),
            vec![crate::land::REPAIR.into()],
        );
        Questions::open().put(&mut q).unwrap();
        state.merge_repairs.push(crate::run::MergeRepair {
            question: q.id.clone(),
            head: head.clone(),
            pr: state.pr.as_ref().unwrap().url.clone(),
            reviews: Vec::new(),
            gate: Vec::new(),
            gate_head: None,
            gate_fixes: Vec::new(),
            pre_gate: Vec::new(),
            phase: MergeRepairPhase::Fixing,
            failure: None,
        });
        state.dirty_repair.checkpoint.as_mut().unwrap().provenance = Provenance::MergeRepair {
            question: q.id.clone(),
        };
        // Unanswered: no authority, nothing changed.
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(
            state.dirty_repair.hold.as_ref().unwrap().reason,
            HoldReason::Unauthorized
        );
        assert_eq!(git::rev_parse(&wt(&state), "HEAD").await.unwrap(), head);
        // The owner's answer is the authority the checkpoint carries.
        q.answer(Answer::Choice(crate::land::REPAIR.into()))
            .unwrap();
        Questions::open().put(&mut q).unwrap();
        assert!(matches!(
            reconcile(&mut state).await.unwrap(),
            Reconciled::Saved { .. }
        ));

        // An adopted instruction revision authorizes its own repair.
        let (_tmp, mut state, head) = sealed_land_repair().await;
        let url = state.pr.as_ref().unwrap().url.clone();
        crate::instruction_revision_control::adopt_into_run(
            &mut state,
            "cli/r",
            "instruction-cli-r",
            "revised",
            1,
            &head,
            &url,
        );
        state.merge_repairs.last_mut().unwrap().phase = MergeRepairPhase::Failed;
        state.dirty_repair.checkpoint.as_mut().unwrap().provenance = Provenance::MergeRepair {
            question: "instruction-cli-r".into(),
        };
        assert!(
            authority(
                &state,
                &Provenance::MergeRepair {
                    question: "instruction-cli-r".into()
                }
            )
            .is_ok()
        );
        assert!(matches!(
            reconcile(&mut state).await.unwrap(),
            Reconciled::Saved { .. }
        ));
    }

    #[tokio::test]
    async fn a_failed_save_keeps_the_changes_and_is_bounded() {
        let (_tmp, mut state, head) = sealed_land_repair().await;
        let wt = wt(&state);
        let lock = wt
            .join(".git")
            .join("refs")
            .join("heads")
            .join("winner.lock");
        std::fs::write(&lock, "").unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(
            state.dirty_repair.hold.as_ref().unwrap().reason,
            HoldReason::SaveFailed
        );
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), head);
        assert_eq!(
            std::fs::read_to_string(wt.join("change")).unwrap(),
            "repaired"
        );
        let reported = holds(&state);
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        assert_eq!(holds(&state), reported, "an unchanged failure is not news");
        std::fs::remove_file(&lock).unwrap();
        assert!(matches!(
            reconcile(&mut state).await.unwrap(),
            Reconciled::Saved { .. }
        ));

        let (_tmp, mut state, head) = sealed_land_repair().await;
        state.dirty_repair.saves = MAX_SAVES;
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        let hold = state.dirty_repair.hold.as_ref().unwrap();
        assert_eq!(hold.reason, HoldReason::Exhausted);
        assert!(hold.message.contains("recover-repair"));
        assert_eq!(
            git::rev_parse(&state.winner().unwrap().worktree, "HEAD")
                .await
                .unwrap(),
            head
        );
    }

    #[tokio::test]
    async fn files_magi_never_commits_block_an_exact_save() {
        let (_tmp, mut state, head) = sealed_land_repair().await;
        let wt = wt(&state);
        std::fs::create_dir(wt.join("sub")).unwrap();
        std::fs::write(wt.join("sub").join("Cargo.lock"), "stray").unwrap();
        assert_eq!(reconcile(&mut state).await.unwrap(), Reconciled::Held);
        let hold = state.dirty_repair.hold.as_ref().unwrap();
        assert_eq!(hold.reason, HoldReason::Unpreservable);
        assert!(hold.message.contains("sub/Cargo.lock"), "{}", hold.message);
        assert_eq!(git::rev_parse(&wt, "HEAD").await.unwrap(), head);
        assert!(wt.join("sub").join("Cargo.lock").exists());
    }

    #[tokio::test]
    async fn a_clean_writer_leaves_no_checkpoint_and_wake_facts_ignore_unchanged_holds() {
        let (_tmp, mut state) = fixture().await;
        let wt = wt(&state);
        begin(&mut state, &wt, Provenance::Land { round: 1 }, "fix")
            .await
            .unwrap();
        seal(&mut state, &wt).await.unwrap();
        assert!(state.dirty_repair.is_empty());

        std::fs::write(wt.join("x.txt"), "x").unwrap();
        reconcile(&mut state).await.unwrap();
        let record = serde_json::to_value(&state.dirty_repair).unwrap();
        let first = wake_facts(&record, Some(&wt)).await;
        assert_eq!(first, wake_facts(&record, Some(&wt)).await);
        std::fs::write(wt.join("x.txt"), "y").unwrap();
        assert_ne!(first, wake_facts(&record, Some(&wt)).await);
        assert_eq!(
            wake_facts(&serde_json::Value::Null, Some(&wt)).await,
            serde_json::Value::Null
        );
    }
}
