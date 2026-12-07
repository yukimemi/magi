//! Explicit recovery of a task's public implementation, independent of historical candidates.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    config::{Config, MergeMode},
    git, land,
};

/// Explicit purpose of an existing-PR recovery; never inferred from task prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Validate, publish to the selected PR and request fresh owner-approved landing.
    Land,
    /// Finish after local review, without public delivery.
    Review,
}

/// Inputs of the single configuration load used to start a recovery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigEvidence {
    /// Ordered configuration inputs; remote cache paths include the immutable source commit.
    pub layers: Vec<std::path::PathBuf>,
    /// Task options applied after loading the layers.
    pub overrides: Option<crate::queue::RunOverrides>,
    /// Daemon merge override, only when this task inherits daemon options.
    pub daemon_merge: Option<String>,
}

/// Durable operator selection. Only the recovery command creates this record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    /// Existing pull request in this repository.
    pub url: String,
    /// Task-scoped public branch.
    pub branch: String,
    /// Initial public publication lease, independent of the implementation source.
    pub head: String,
    /// Full immutable source commit; older selections used the public lease.
    #[serde(default)]
    pub source_head: Option<String>,
    /// Historical run explicitly selected to prove a launcher rebase.
    #[serde(default)]
    pub source_run: Option<String>,
    /// Immutable proof, recomputed before starting or resuming work.
    #[serde(default)]
    pub source_proof: Option<Box<SourceProof>>,
    /// Missing on old records: requires an explicit new selection before work.
    #[serde(default)]
    pub disposition: Option<Disposition>,
    /// Criteria the operator approved, retained without rewriting them.
    pub instruction: String,
    /// Approval generation: a later selection does not resume an earlier run.
    pub approved_at: jiff::Timestamp,
}

/// Audit receipt for ending delivery ownership without discarding source history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedRetirement {
    /// Closed, unmerged pull request URL.
    pub old_pr: String,
    /// Native inquiry whose accepted legacy effect was cancelled.
    pub inquiry: String,
    /// Exact replacement selection, including its approval generation.
    pub selection: Selection,
    /// Repository assignment owning both executions.
    pub assignment: usize,
    /// Time of the original retirement save.
    pub at: jiff::Timestamp,
}

/// Independent authority for a new implementation, not an existing-PR selection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClosedReplacement {
    /// Exact implementer selection dispatched by the daemon.
    pub selection: crate::merge_decision::Replacement,
    /// Native inquiry proving the old repair was settled.
    pub inquiry: String,
    /// Full public head observed on the closed PR.
    pub head: String,
    /// Repository assignment generation.
    pub assignment: usize,
    /// Instruction generation authorized by the owner.
    pub instruction_rev: u64,
    /// Exact instruction authorized by the owner.
    pub instruction: String,
    /// Original retirement time.
    pub at: jiff::Timestamp,
    /// Single successor execution, recorded before agent dispatch.
    pub successor: Option<String>,
    /// Successor PR once published.
    pub successor_pr: Option<String>,
    /// Authenticated owner channel that authorized retirement.
    pub actor: String,
}

/// Explicit owner selection for replacing a closed PR.
pub struct ClosedRequest<'a> {
    /// Task ID.
    pub task: &'a str,
    /// Full historical run ID.
    pub run: &'a str,
    /// Closed PR URL.
    pub pr: &'a str,
    /// Full public head SHA.
    pub head: &'a str,
    /// Settled native repair inquiry ID.
    pub inquiry: &'a str,
    /// Exact implementer ID.
    pub agent: &'a str,
    /// Terminal or authenticated owner chat identity.
    pub actor: &'a str,
}

/// Select and retire a deliberately closed PR after a completed repair.
pub async fn replace_closed(
    queue: &crate::queue::Queue,
    home: &Path,
    request: ClosedRequest<'_>,
) -> Result<()> {
    replace_closed_with(queue, home, request, observe_closed).await
}

async fn replace_closed_with(
    queue: &crate::queue::Queue,
    home: &Path,
    request: ClosedRequest<'_>,
    observe: impl AsyncFnOnce(&crate::run::RunState, &str, &str) -> Result<()>,
) -> Result<()> {
    let ClosedRequest {
        task: task_id,
        run: run_id,
        pr: pr_url,
        head,
        inquiry: inquiry_id,
        agent,
        actor,
    } = request;
    use crate::{
        ask::Questions,
        queue::TaskStatus,
        run::{Liveness, RunState, RunStatus},
        task_decision::Status,
    };
    ensure!(
        crate::run::is_run_id(run_id)
            && head.len() == 40
            && head.bytes().all(|b| b.is_ascii_hexdigit()),
        "full run ID and head SHA required"
    );
    let id = queue.resolve_id(task_id)?;
    let _claim = queue.claim(&id)?;
    let task = queue.get(&id)?;
    let outbox = crate::task_inquiry::Outbox::at(home);
    let _effect = outbox.execution_claim(inquiry_id)?;
    let mut other_effects = Vec::new();
    for other in outbox.list()? {
        if other.id != inquiry_id
            && (other.task == id || other.run.as_deref() == Some(run_id))
            && other.decision.is_some()
        {
            other_effects.push(outbox.execution_claim(&other.id)?);
        }
    }
    let _owner = crate::pr_head::owner_lock(home, run_id)?;
    let _execution = crate::driver::maintenance(home, run_id)?;
    let mut state = RunState::load_under(run_id, home)?;
    state.ensure_directory(run_id)?;
    let repo = git::toplevel(&task.repo).await?.canonicalize()?;
    ensure!(
        state.origin.as_ref().and_then(|o| o.task.as_deref()) == Some(id.as_str())
            && state.task_assignment == task.reassignments.len()
            && git::toplevel(&state.repo).await?.canonicalize()? == repo,
        "run does not own the current repository assignment"
    );
    if let Some(saved) = &state.closed_replacement {
        ensure!(
            saved.inquiry == inquiry_id
                && saved.head == head
                && saved.selection.pr == pr_url
                && saved.selection.agent == agent
                && saved.assignment == task.reassignments.len()
                && saved.instruction_rev == task.instruction_rev
                && saved.instruction == task.instruction,
            "different or stale retirement selection"
        );
        if task.replacement.as_ref() == Some(&saved.selection) {
            return Ok(());
        }
        ensure!(saved.successor.is_none(), "replacement already dispatched");
        ensure!(
            task.operator_decided_at.is_none_or(|at| at <= saved.at),
            "a later owner decision superseded the partial retirement"
        );
    }
    ensure!(
        task.execution_runs().last().is_some_and(|r| r == run_id)
            && (task.status.runnable() || task.status == TaskStatus::Held)
            && task
                .replacement
                .as_ref()
                .is_none_or(|pin| state.replaces.as_ref() == Some(pin))
            && task.review_branch.is_none()
            && task.pr_recovery.is_none()
            && task.blocked_by.is_empty()
            && task.resume_override.is_none()
            && task.disk_resume_run.is_none()
            && task.sync_only.is_none(),
        "task is not stopped at the selected execution or has competing recovery"
    );
    ensure!(
        state.liveness_under(
            home,
            crate::daemon::is_working_on_other(home, run_id, jiff::Timestamp::now())?
        ) == Liveness::Dead,
        "obsolete execution is live or unknown"
    );
    ensure!(
        !state.released()
            && state.retired_to.is_none()
            && state.pr_taken_over_by.is_none()
            && state.closed_pr_retirement.is_none()
            && !state.pr_publication_pending
            && state.pr_publication.as_ref().is_none_or(|p| {
                p.head == head
                    && state.pr_branch() == Some(p.branch.as_str())
                    && state.pr_pushed_head.as_deref() == Some(head)
            })
            && state.land_armed_head.is_none()
            && (!state.land_sync_pending
                // Every landing resume sets this flag before observing the PR.
                // A completed repair can publish and then observe closure before
                // the ordinary synchronization path consumes the flag.
                || ((matches!(state.status, RunStatus::Ready | RunStatus::Blocked)
                    || (state.status == RunStatus::Superseded && state.closed_replacement.is_some()))
                    && state.pr.as_ref().is_some_and(|pr| pr.state == "closed")
                    && state.pr_publication.is_some()
                    && state.merge_repairs.iter().any(|r| r.phase == crate::run::MergeRepairPhase::Complete)))
            && !state.has_unconsumed_land_sync_authorization()
            && state.github_text.as_ref().is_none_or(|g| g.resolved)
            && state.land_rebase_from.is_none()
            && state.land_sync_target.is_none()
            && state.land_sync_checkpoint.is_none()
            && state.pending_sync_only().is_none()
            && state.sequencer_stop.is_none()
            && state.merge_decision.is_none()
            && state.pr_merged_head.is_none()
            && state.unfinished_instruction_revision().is_none()
            && state
                .repair_grants
                .iter()
                .all(|r| r.phase == crate::repair_budget::Phase::Complete)
            && state
                .merge_repairs
                .iter()
                .all(|r| r.phase == crate::run::MergeRepairPhase::Complete)
            && (((state.status.resumable()
                || (state.status == RunStatus::Ready
                    && state.pr.as_ref().is_some_and(|pr| pr.state == "closed")))
                && state.config.graph.land
                && state
                    .pr
                    .as_ref()
                    .is_some_and(|pr| matches!(pr.state.as_str(), "open" | "closed"))
                && state
                    .merge
                    .as_ref()
                    .is_some_and(|m| m.mode == MergeMode::Pr && !m.empty))
                || (state.closed_replacement.is_some() && state.status == RunStatus::Superseded)),
        "execution has competing ownership or unresolved effects"
    );
    let pr = state.pr.as_ref().context("missing old PR")?;
    ensure!(
        pr.url == pr_url && state.pr_pushed_head.as_deref() == Some(head),
        "recorded PR or head differs"
    );
    let inquiry = outbox.get(inquiry_id)?;
    let question_id = inquiry
        .key
        .strip_prefix("question:")
        .context("not a repair decision")?;
    let questions = Questions::at(home.join("questions"));
    let question = questions.read_history(question_id)?;
    let decision = inquiry.decision.as_ref().context("missing decision")?;
    ensure!(
        inquiry.task == id
            && inquiry.run.as_deref() == Some(run_id)
            && git::toplevel(&inquiry.repo).await?.canonicalize()? == repo
            && question.id == question_id
            && question.run == run_id
            && question.node == land::APPROVAL_NODE
            && question
                .merge_target
                .as_ref()
                .is_some_and(|target| target.pr == pr_url)
            && question.resolution().as_deref() == Some(land::REPAIR)
            && decision.status == Status::Resolved
            && decision.error.is_none()
            && !decision.legacy_settled
            && decision.closure != Some(crate::task_decision::Closure::Obsolete)
            && question.answered_at.is_some()
            && ((decision.request.as_deref()
                == Some(format!("decision: {}", land::REPAIR).as_str())
                && decision.source_answer_at == question.answered_at)
                || (decision.closure == Some(crate::task_decision::Closure::Applied)
                    && decision.request.is_none()
                    && decision.source_answer_at.is_none()))
            && state
                .merge_repairs
                .iter()
                .any(|r| r.question == question.id && r.pr == pr_url)
            && crate::task_chat::effect_receipt(home, queue, &question, Some(&id))?.is_some(),
        "repair decision lacks a settled complete effect receipt"
    );
    for other in outbox.list()? {
        ensure!(
            (other.task != id && other.run.as_deref() != Some(run_id))
                || other
                    .decision
                    .as_ref()
                    .is_none_or(|d| d.status == Status::Resolved
                        && d.error.is_none()
                        && !d.legacy_settled
                        && (d.closure != Some(crate::task_decision::Closure::Obsolete)
                            || d.request.is_none())),
            "unresolved decision {}",
            other.id
        );
    }
    let pending = crate::task_chat::migration_pending(home)?;
    let issues = crate::task_chat::migration_issues(home);
    ensure!(
        !issues.iter().any(|i| i.id == "migration"),
        "inquiry migration requires reconciliation"
    );
    for qid in crate::queue::record_ids(&home.join("questions"), "json")? {
        let other = questions.read_history(&qid)?;
        if other.run == run_id {
            ensure!(
                !other.status.open()
                    && (qid == question.id
                        || !questions.held_reply(&qid)
                        || outbox.get(&qid).is_ok_and(|record| {
                            record.task == id
                                && record.run.as_deref() == Some(run_id)
                                && record.decision.is_some_and(|d| {
                                    d.status == Status::Resolved
                                        && d.error.is_none()
                                        && !d.legacy_settled
                                        && d.closure
                                            == Some(crate::task_decision::Closure::Obsolete)
                                        && d.request.is_none()
                                })
                        }))
                    && !pending.contains(&qid)
                    && !issues.iter().any(|i| i.id == qid),
                "unsettled legacy question {qid}"
            );
        }
    }
    let explicit = task.overrides.as_ref().and_then(|o| o.config.as_deref());
    let (mut config, _) = Config::discover(&task.repo, explicit)?;
    if let Some(overrides) = &task.overrides {
        overrides.apply(&mut config);
    }
    config.agent(agent)?;
    ensure!(
        !git::checked_rebase_in_progress(&home.join("runs").join(run_id).join("rebase")).await?,
        "landing rebase is in progress in scratch worktree"
    );
    observe(&state, pr_url, head).await?;
    retain_sources(&task, home)?;
    if state.closed_replacement.is_none() {
        state.closed_replacement = Some(ClosedReplacement {
            selection: crate::merge_decision::Replacement {
                question: question.id,
                run: run_id.into(),
                pr: pr_url.into(),
                agent: agent.into(),
                context: format!(
                    "Previous PR {pr_url} was closed unmerged. Owner explicitly selected a new implementation.\nReview evidence:\n{}",
                    serde_json::to_string(&state.reviews)?
                ),
            },
            inquiry: inquiry_id.into(),
            head: head.into(),
            assignment: task.reassignments.len(),
            instruction_rev: task.instruction_rev,
            instruction: task.instruction.clone(),
            at: jiff::Timestamp::now(),
            successor: None,
            successor_pr: None,
            actor: actor.into(),
        });
        state.status = RunStatus::Superseded;
        state.pr.as_mut().unwrap().state = "closed".into();
        state.event(
            "recovery",
            "Owner explicitly retired closed PR for replacement",
        );
        state.save_under(home)?;
    }
    let receipt = state.closed_replacement.as_ref().unwrap();
    let selected = receipt.selection.clone();
    let snapshot = serde_json::to_value(&task)?;
    ensure!(
        queue.modify(&id, |current| {
            if serde_json::to_value(&*current).ok().as_ref() != Some(&snapshot) {
                return false;
            }
            let attempts = current.attempts;
            current.release_operator("retire-closed-pr", Some(inquiry_id));
            current.requeue();
            current.attempts = attempts;
            current.review_of = None;
            current.replacement = Some(selected);
            current.operator_decided_at = Some(receipt.at);
            true
        })?,
        "task changed during retirement; repeat the exact request"
    );
    Ok(())
}

pub(crate) async fn observe_closed(
    state: &crate::run::RunState,
    pr_url: &str,
    head: &str,
) -> Result<()> {
    land::ensure_same_repo(
        &land::repo_slug(&state.repo).await?,
        &land::slug_of_pr_url(pr_url).context("invalid PR URL")?,
    )?;
    let view = land::gh(&state.repo, &[
        "pr".into(), "view".into(), pr_url.into(), "--json".into(),
        "url,state,headRefOid,headRefName,baseRefName,isCrossRepository,autoMergeRequest,mergedAt".into(),
    ]).await?;
    ensure!(view.ok, "cannot observe closed PR: {}", view.combined());
    verify_closed(state, pr_url, head, &serde_json::from_str(&view.stdout)?)
}

fn verify_closed(
    state: &crate::run::RunState,
    pr_url: &str,
    head: &str,
    live: &serde_json::Value,
) -> Result<()> {
    ensure!(
        live["url"] == pr_url
            && live["state"] == "CLOSED"
            && live["headRefOid"] == head
            && state.pr_branch().is_some()
            && live["headRefName"].as_str() == state.pr_branch()
            && live["baseRefName"] == state.base_branch
            && live["isCrossRepository"] == false
            && live.get("autoMergeRequest").is_some_and(|v| v.is_null())
            && live.get("mergedAt").is_some_and(|v| v.is_null()),
        "PR is not provably closed unmerged at the recorded head"
    );
    Ok(())
}

/// Explicit terminal-only reconciliation of a cancelled legacy approval.
pub async fn retire_closed(
    queue: &crate::queue::Queue,
    home: &Path,
    task_id: &str,
    run_id: &str,
    inquiry_id: &str,
) -> Result<()> {
    retire_closed_with(
        queue,
        home,
        task_id,
        run_id,
        inquiry_id,
        async |task, state, selected| {
            let lifecycle = land::lifecycle(
                &task.repo,
                &state.pr.as_ref().context("missing old PR")?.url,
            )
            .await?;
            if matches!(lifecycle, land::PrLifecycle::Closed) {
                let (remote, base) = replacement_target(task, selected).await?;
                selected
                    .verify(&task.repo, &remote, &base, &selected.head)
                    .await?;
            }
            Ok(lifecycle)
        },
    )
    .await
}

async fn replacement_target(
    task: &crate::queue::Task,
    selected: &Selection,
) -> Result<(String, String)> {
    let explicit = task.overrides.as_ref().and_then(|o| o.config.as_deref());
    let (mut config, _) = Config::discover(&task.repo, explicit)?;
    if let Some(overrides) = &task.overrides {
        overrides.apply(&mut config);
    }
    selected.configure(&mut config)?;
    let base = git::merge_base_branch(
        &task.repo,
        &config.merge.remote,
        config.merge.base.as_deref(),
    )
    .await?;
    Ok((config.merge.remote, base))
}

async fn retire_closed_with(
    queue: &crate::queue::Queue,
    home: &Path,
    task_id: &str,
    run_id: &str,
    inquiry_id: &str,
    observe: impl AsyncFnOnce(
        &crate::queue::Task,
        &crate::run::RunState,
        &Selection,
    ) -> Result<land::PrLifecycle>,
) -> Result<()> {
    use crate::{
        ask::Questions,
        queue::{HoldSource, TaskStatus},
        run::{Liveness, RunState, RunStatus},
    };
    let id = queue.resolve_id(task_id)?;
    let _claim = queue.claim(&id)?;
    let task = queue.get(&id)?;
    ensure!(
        task.fresh_start && task.execution_runs().last().is_some_and(|r| r == run_id),
        "retirement requires the latest execution and an already selected fresh start"
    );
    let selected = task
        .pr_recovery
        .clone()
        .with_context(|| format!("no saved replacement selection; for a deliberately closed PR after settled repair use `magi task control retire-closed-pr {id} --run {run_id} --pr <url> --head <full-sha> --decision-id <inquiry-id> --agent <id>`"))?;
    selected.check_retained_task(&task, home)?;
    ensure!(
        selected.disposition == Some(Disposition::Land),
        "replacement must be selected for delivery"
    );
    let outbox = crate::task_inquiry::Outbox::at(home);
    let _effect = outbox.execution_claim(inquiry_id)?;
    let inquiry = outbox.get(inquiry_id)?;
    ensure!(crate::run::is_run_id(run_id), "full run id required");
    let _owner = crate::pr_head::owner_lock(home, run_id)?;
    let state = RunState::load_under(run_id, home)?;
    ensure!(
        state.liveness_under(
            home,
            crate::daemon::is_working_on_other(home, run_id, jiff::Timestamp::now())?
        ) == Liveness::Dead,
        "obsolete execution is live or unknown"
    );
    let _execution = crate::driver::maintenance(home, run_id)?;
    let mut state = RunState::load_under(run_id, home)?;
    let repo = git::toplevel(&task.repo).await?.canonicalize()?;
    ensure!(
        state.id == run_id
            && state.origin.as_ref().and_then(|o| o.task.as_deref()) == Some(task.id.as_str())
            && state.task_assignment == task.reassignments.len()
            && git::toplevel(&state.repo).await?.canonicalize()? == repo
            && inquiry.task == task.id
            && inquiry.run.as_deref() == Some(run_id)
            && git::toplevel(&inquiry.repo).await?.canonicalize()? == repo,
        "retirement ownership does not match task, run and repository assignment"
    );
    ensure!(
        !state.released()
            && state.retired_to.is_none()
            && state.pr_taken_over_by.is_none()
            && !state.pr_publication_pending
            && state.land_armed_head.is_none()
            && !state.land_sync_pending
            && state.land_rebase_from.is_none()
            && state.land_sync_target.is_none()
            && state.sequencer_stop.is_none()
            && state.merge_repairs.is_empty()
            && state.merge_decision.is_none()
            && state.pr_merged_head.is_none(),
        "execution has competing ownership or an unresolved publication or repair checkpoint"
    );
    let pr = state.pr.as_ref().context("missing old PR")?;
    ensure!(
        pr.url != selected.url
            && land::slug_of_pr_url(&pr.url) == land::slug_of_pr_url(&selected.url),
        "replacement must be a different PR in the same repository"
    );
    let approval = state
        .land_approval
        .as_ref()
        .context("missing old approval binding")?;
    let questions = Questions::at(home.join("questions"));
    let question = questions.read_history(&approval.question)?;
    let decision = inquiry
        .decision
        .as_ref()
        .context("missing native decision")?;
    ensure!(
        inquiry.id == inquiry_id
            && inquiry.key == format!("question:{}", approval.question)
            && question.id == approval.question
            && question.run == run_id
            && question.node == land::APPROVAL_NODE
            && question
                .merge_target
                .as_ref()
                .is_some_and(|t| t.pr == pr.url && t.head == approval.head)
            && decision.status == crate::task_decision::Status::Resolved
            && decision.legacy_settled
            && decision.request.as_deref() == Some("decision: merge")
            && decision.error.is_none()
            && decision.source_answer_at.is_some()
            && decision.source_answer_at == question.answered_at
            && question.resolution().as_deref() == Some("merge")
            && !task.actions_applied.contains(&question.id)
            && !task.decision_effects.contains_key(inquiry_id)
            && !task.decision_effects.contains_key(&question.id),
        "old approval lacks an explicit settled cancellation or has conflicting effect evidence"
    );
    for other in outbox
        .list()
        .context("reading the obsolete run's inquiries")?
    {
        ensure!(
            other.id == inquiry_id
                || other.run.as_deref() != Some(run_id)
                || other
                    .decision
                    .as_ref()
                    .is_none_or(|d| { d.status == crate::task_decision::Status::Resolved }),
            "inquiry {} of this run still has an unresolved decision; reconcile it first",
            other.id
        );
    }
    let pending = crate::task_chat::migration_pending(home)?;
    let issues = crate::task_chat::migration_issues(home);
    ensure!(
        !issues.iter().any(|issue| issue.id == "migration"),
        "inquiry migration needs reconciliation"
    );
    for id in crate::queue::record_ids(&home.join("questions"), "json")? {
        let other = questions.read_history(&id)?;
        if other.run != run_id || id == approval.question {
            continue;
        }
        ensure!(
            !other.status.open()
                && !questions.held_reply(&id)
                && !pending.contains(&id)
                && !issues.iter().any(|issue| issue.id == id),
            "legacy question {id} of this run still needs reconciliation"
        );
    }
    let expected_hold =
        |reason: &str| reason.starts_with(&format!("Existing PR belongs to run {run_id};"));
    ensure!(
        task.status == TaskStatus::Queued
            || (task.status == TaskStatus::Held
                && task.hold_source == Some(HoldSource::Machine)
                && task.hold_reason.as_deref().is_some_and(expected_hold)),
        "task is not queued or held for this exact obsolete public owner"
    );
    let receipt = ClosedRetirement {
        old_pr: pr.url.clone(),
        inquiry: inquiry_id.into(),
        selection: selected.clone(),
        assignment: task.reassignments.len(),
        at: state
            .closed_pr_retirement
            .as_ref()
            .map_or_else(jiff::Timestamp::now, |r| r.at),
    };
    if let Some(saved) = &state.closed_pr_retirement {
        ensure!(
            saved == &receipt && state.status == RunStatus::Superseded && pr.state == "closed",
            "retirement receipt differs from this request"
        );
    } else {
        ensure!(
            crate::handover::landing_checkpoint(&state),
            "old run is not a retained public owner"
        );
    }
    match observe(&task, &state, &selected).await {
        Ok(land::PrLifecycle::Closed) => {}
        Ok(land::PrLifecycle::Merged) => anyhow::bail!(
            "old PR {} was merged; use merged-PR correction rather than retirement",
            pr.url
        ),
        Ok(land::PrLifecycle::Open) => anyhow::bail!("old PR {} is still open", pr.url),
        Err(error) => return Err(error.context("cannot verify old PR lifecycle or replacement")),
    }
    selected.verify_source_under(&task.repo, home).await?;
    retain_sources(&task, home)?;
    if state.closed_pr_retirement.is_none() {
        state.pr.as_mut().unwrap().state = "closed".into();
        state.status = RunStatus::Superseded;
        state.closed_pr_retirement = Some(receipt);
        state.event(
            "recovery",
            "explicitly retired cancelled closed PR delivery ownership",
        );
        state.save_under(home)?;
    }
    // The cancelled question remains quarantined, including its original answer.
    // No legacy consumer may interpret cancellation as a fallback decision.
    if task.status == TaskStatus::Held {
        ensure!(
            queue.modify(&task.id, |current| {
                if current.status != task.status
                    || current.held_at != task.held_at
                    || current.hold_reason != task.hold_reason
                    || current.hold_source != task.hold_source
                    || current.pr_recovery != task.pr_recovery
                    || current.operator_decided_at != task.operator_decided_at
                    || current.runs != task.runs
                    || current.reassignments.len() != task.reassignments.len()
                    || !current.fresh_start
                {
                    return false;
                }
                let attempts = current.attempts;
                current.release();
                current.attempts = attempts;
                current.fresh_start = true;
                true
            })?,
            "task changed during retirement; inspect its current hold before retrying"
        );
    }
    Ok(())
}

mod lineage;
pub use lineage::SourceProof;

const RETAIN_SOURCES: &str = "retain-recovery-sources";

/// Preserve every historical run's source artifacts before releasing a recovery task.
/// A sidecar survives stale run-state saves and applies even to older run schemas.
pub fn retain_sources(task: &crate::queue::Task, home: &Path) -> Result<()> {
    for id in task.runs.iter().collect::<std::collections::BTreeSet<_>>() {
        ensure!(
            crate::run::is_run_id(id),
            "invalid historical run id; refusing source retention"
        );
        let dir = home.join("runs").join(id);
        ensure!(
            dir.is_dir(),
            "historical run {id} is missing; cannot retain its sources"
        );
        std::fs::write(dir.join(RETAIN_SOURCES), &task.id)
            .with_context(|| format!("retaining sources of historical run {id}"))?;
    }
    Ok(())
}

/// Return the retention reason rather than silently treating fold as successful.
pub(crate) fn source_retention_reason(home: &Path, state: &crate::run::RunState) -> Option<String> {
    if explicit_sources_retained(home, &state.id) {
        return Some("explicitly retained recovery source".into());
    }
    // A confirmed merge admits fold preflight even while the queue is held.
    // fold_run must still prove each deletion target under its ownership and
    // output locks. Ready/Failed/Superseded and PR creation alone do not qualify.
    if state.status == crate::run::RunStatus::Merged
        && state.merge.as_ref().is_some_and(|merged| merged.ok)
    {
        return None;
    }
    crate::queue::Queue::at(home.join("queue"))
        .list()
        .iter()
        // Queue completion does not prove that every historical candidate
        // landed. In particular, Superseded and Failed-without-tally runs
        // may still own independent implementations. Keep those sources
        // until recovery transfers them or confirmed-merge preflight captures
        // durable source evidence; Done is not deletion authority.
        .find(|task| task.runs.contains(&state.id))
        .map(|task| {
            format!(
                "source of task {}; inspect recovery lineage before folding",
                task.id
            )
        })
}

pub(crate) fn explicit_sources_retained(home: &Path, id: &str) -> bool {
    home.join("runs")
        .join(id)
        .join(RETAIN_SOURCES)
        .try_exists()
        .unwrap_or(true)
}

/// Resolve the public branch from an existing task's retained PR history.
/// Older runs published their winner directly instead of a task-scoped head.
pub fn recovery_branch(task: &crate::queue::Task, home: &Path, url: &str) -> String {
    task.execution_runs()
        .iter()
        .rev()
        .find_map(|id| {
            let run = crate::run::RunState::load_under(id, home).ok()?;
            if !task.assignment_accepts(&run)
                || run.origin.as_ref()?.task.as_deref() != Some(task.id.as_str())
                || run.pr.as_ref()?.url != url
                || run.pr.as_ref()?.state != "open"
                || (run.status != crate::run::RunStatus::Ready && run.pr_recovery.is_none())
            {
                return None;
            }
            if run.pr_taken_over_by.is_some() || run.retired_to.is_some() {
                return None;
            }
            run.pr_branch().map(str::to_owned)
        })
        .unwrap_or_else(|| task.publication_branch())
}

impl Selection {
    /// Immutable implementation commit, distinct from the public update lease.
    pub fn source(&self) -> &str {
        self.source_head.as_deref().unwrap_or(&self.head)
    }

    /// Reconcile only the delivery controls; preserve all other resolved settings.
    pub fn configure(&self, config: &mut Config) -> Result<()> {
        match self.disposition {
            Some(Disposition::Land) => {
                ensure!(
                    config.graph.reviewers > 0 && config.graph.review_rounds > 0,
                    "delivery requires at least one reviewer and review round"
                );
                ensure!(
                    !config.verify.gate.is_empty()
                        && config.verify.gate.iter().all(|s| !s.trim().is_empty()),
                    "delivery requires nonempty verify.gate commands; configure the repository's documented gate in a machine/repository layer or recover-pr --config <complete-config>"
                );
                ensure!(
                    !config.verify.e2e.is_empty()
                        && config.verify.e2e.iter().all(|s| !s.trim().is_empty()),
                    "delivery requires nonempty verify.e2e commands; configure the repository's required real-machine checks before recover-pr --disposition land"
                );
                config.merge.mode = MergeMode::Pr;
                config.graph.land = true;
                config.graph.land_approval = true;
            }
            Some(Disposition::Review) => {
                config.merge.mode = MergeMode::None;
                config.graph.land = false;
            }
            None => anyhow::bail!(
                "recovery disposition is missing; select the public head again with recover-pr --disposition land or --disposition review (and --source-head <full-SHA> to preserve a reviewed fix)"
            ),
        }
        Ok(())
    }

    /// Prove the adopted fix contains the selected public implementation.
    pub async fn verify_source(&self, repo: &Path) -> Result<()> {
        if self.source_proof.is_some() {
            self.verify_source_under(repo, &crate::run::home()).await
        } else {
            self.verify_source_under(repo, Path::new("")).await
        }
    }

    async fn verify_source_under(&self, repo: &Path, home: &Path) -> Result<()> {
        let source = git::rev_parse(repo, &format!("{}^{{commit}}", self.source())).await?;
        ensure!(
            source == self.source(),
            "source-head must resolve to its full commit SHA"
        );
        if let Some(proof) = &self.source_proof {
            // Historical state is large; keep replay out of the caller's future storage.
            let actual = Box::pin(lineage::prove(self, repo, home, &proof.current_base)).await?;
            ensure!(
                &actual == proof.as_ref(),
                "saved source proof changed; select the source again"
            );
        } else {
            ensure!(
                git::is_ancestor(repo, &self.head, &source).await,
                "source-head does not preserve the selected public implementation by ancestry; supply --source-run <retained-run-id> for a recorded launcher rebase"
            );
            ensure!(
                self.source_run.is_none(),
                "source-run requires a saved source proof; select again"
            );
        }
        Ok(())
    }

    /// Select and persist evidence without changing the implementation or public lease.
    pub async fn prepare_source(
        &mut self,
        repo: &Path,
        home: &Path,
        current_base: &str,
    ) -> Result<()> {
        ensure!(
            self.source_proof.is_none(),
            "source proof is already selected; refusing to replace saved evidence"
        );
        if self.source_run.is_some() {
            self.source_proof = Some(Box::new(
                Box::pin(lineage::prove(self, repo, home, current_base)).await?,
            ));
            Ok(())
        } else {
            self.verify_source(repo).await
        }
    }

    /// Confirm initial-assignment task identity and immutable criteria.
    pub fn check_task(&self, task: &str, instruction: &str) -> Result<()> {
        self.check_task_assignment(task, instruction, 0)
    }

    /// Confirm the exact repository assignment as well as task and criteria.
    pub fn check_task_assignment(
        &self,
        task: &str,
        instruction: &str,
        assignment: usize,
    ) -> Result<()> {
        ensure!(
            self.branch == crate::run::task_pr_branch_name(task, assignment),
            "recovery head belongs to another task or repository assignment"
        );
        self.check_criteria(instruction)
    }

    /// Validate a selection against the current task assignment and retained PR.
    pub fn check_retained_task(&self, task: &crate::queue::Task, home: &Path) -> Result<()> {
        ensure!(
            self.branch == recovery_branch(task, home, &self.url),
            "recovery head belongs to another task or repository assignment"
        );
        ensure!(
            self.source_run
                .as_ref()
                .is_none_or(|id| task.execution_run(id)),
            "source-run belongs to another task or repository assignment"
        );
        self.check_criteria(&task.instruction)
    }

    fn check_criteria(&self, instruction: &str) -> Result<()> {
        ensure!(
            self.instruction == instruction,
            "recovery criteria changed; select the public head again"
        );
        ensure!(
            [self.head.as_str(), self.source()]
                .iter()
                .all(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())),
            "recovery requires a full commit SHA"
        );
        Ok(())
    }

    /// Read-only forge validation plus fetch; no local branch is moved or pushed.
    pub async fn verify(&self, repo: &Path, remote: &str, base: &str, lease: &str) -> Result<()> {
        let pr_repo = land::slug_of_pr_url(&self.url).context("invalid recovery PR URL")?;
        for args in [
            vec!["remote", "get-url", "--all", remote],
            vec!["remote", "get-url", "--push", "--all", remote],
        ] {
            let urls = git::git(repo, &args).await?;
            ensure!(
                !urls.trim().is_empty(),
                "recovery remote has no repository URL"
            );
            for url in urls.lines() {
                let remote_repo =
                    remote_slug(url).context("cannot prove recovery remote repository identity")?;
                land::ensure_same_repo(&remote_repo, &pr_repo)?;
            }
        }
        self.verify_forge_with(Path::new("gh"), repo, base, lease)
            .await?;
        let fetched = git::fetch(repo, remote, &self.branch).await?;
        ensure!(
            fetched.ok(),
            "fetch selected public head failed: {}",
            fetched.stderr
        );
        let fetched_head =
            git::rev_parse(repo, &format!("refs/remotes/{remote}/{}", self.branch)).await?;
        ensure!(
            fetched_head == lease,
            "public head moved; select and approve its new head before recovery"
        );
        ensure!(
            git::remote_head(repo, remote, &self.branch)
                .await?
                .as_deref()
                == Some(lease),
            "public head lease changed during recovery"
        );
        Ok(())
    }

    async fn verify_forge_with(
        &self,
        program: &Path,
        repo: &Path,
        base: &str,
        lease: &str,
    ) -> Result<()> {
        let found = land::find_open_pr_with(program, repo, &self.branch, base).await?;
        ensure!(
            matches!(found, land::OpenPr::One { ref url, .. } if url == &self.url),
            "selected PR is not the unique open task PR in this repository"
        );
        let view = land::gh_with(
            program,
            repo,
            &[
                "pr".into(),
                "view".into(),
                self.url.clone(),
                "--json".into(),
                "headRefName,headRefOid,baseRefName,state,isCrossRepository".into(),
            ],
        )
        .await?;
        ensure!(view.ok, "could not verify selected PR: {}", view.combined());
        validate_view(&view.stdout, &self.branch, base, lease)
    }
}

// Require a recognizable forge URL rather than guessing through local paths or SSH aliases.
fn remote_slug(url: &str) -> Option<String> {
    let url = url
        .trim()
        .trim_end_matches('/')
        .strip_suffix(".git")
        .unwrap_or(url.trim().trim_end_matches('/'));
    let (host, path) = if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("ssh://"))
    {
        let (authority, path) = rest.split_once('/')?;
        (authority.rsplit('@').next()?, path)
    } else {
        let (authority, path) = url.split_once(':')?;
        let (_, host) = authority.split_once('@')?;
        (host, path)
    };
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if host.is_empty() || owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{host}/{owner}/{repo}"))
}

fn validate_view(raw: &str, branch: &str, base: &str, lease: &str) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct View {
        head_ref_name: String,
        head_ref_oid: String,
        base_ref_name: String,
        state: String,
        is_cross_repository: bool,
    }
    let view: View = serde_json::from_str(raw).context("selected public head metadata")?;
    ensure!(
        view.state == "OPEN"
            && !view.is_cross_repository
            && view.head_ref_name == branch
            && view.base_ref_name == base,
        "selected PR ownership or base changed"
    );
    ensure!(
        view.head_ref_oid == lease,
        "selected public head moved; refusing recovery"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn settled_repair_closed_pr_requires_explicit_replacement() {
        settled_repair_closed_pr(false).await;
    }

    #[tokio::test]
    async fn migrated_applied_repair_can_authorize_closed_pr_retirement() {
        settled_repair_closed_pr(true).await;
    }

    async fn settled_repair_closed_pr(migrated: bool) {
        use crate::{
            ask::{Answer, Question, Questions},
            queue::{Queue, Source, Task, TaskStatus},
            run::{MergeOutcome, Origin, PrRecord, RunState, RunStatus},
            task_decision::Decision,
            task_inquiry::{Inquiry, Outbox},
        };
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        git::git(repo.path(), &["init"]).await.unwrap();
        let queue = Queue::at(home.path().join("queue"));
        let mut task = Task::new(
            "recover".into(),
            "criteria".into(),
            repo.path().into(),
            Source::Human,
        );
        let explicit = home.path().join("selected.toml");
        std::fs::write(&explicit, "[[agents]]\nid = 'selected'\nkind = 'command'\n").unwrap();
        task.overrides = Some(crate::queue::RunOverrides {
            config: Some(explicit),
            ..Default::default()
        });
        let head = "a".repeat(40);
        let pr = "https://github.com/example/repo/pull/1";
        let mut config = Config::default();
        config
            .agents
            .push(toml::from_str("id = 'selected'\nkind = 'command'").unwrap());
        config.graph.land = true;
        let mut state = RunState::new(
            repo.path().into(),
            "main".into(),
            head.clone(),
            task.instruction.clone(),
            config,
        );
        state.origin = Some(Origin::queue(&task.id));
        state.status = RunStatus::Blocked;
        state.driver_exited = true;
        state.merge = Some(MergeOutcome {
            mode: MergeMode::Pr,
            ok: false,
            empty: false,
            detail: "held".into(),
        });
        state.pr = Some(PrRecord {
            url: pr.into(),
            number: 1,
            state: "open".into(),
            checks: "green".into(),
            round: 1,
            rounds: 1,
            red_at_merge: vec![],
        });
        state.pr_head = Some("public".into());
        state.pr_pushed_head = Some(head.clone());
        let mut question = Question::new(
            state.id.clone(),
            land::APPROVAL_NODE.into(),
            "land".into(),
            "repair?".into(),
            "approval".into(),
            vec![land::REPAIR.into()],
        );
        question.merge_target = Some(crate::merge_decision::Target {
            pr: pr.into(),
            head: head.clone(),
            language: "en".into(),
        });
        question
            .answer(Answer::Choice(land::REPAIR.into()))
            .unwrap();
        let questions = Questions::at(home.path().join("questions"));
        questions.put(&mut question).unwrap();
        state.merge_repairs.push(crate::run::MergeRepair {
            question: question.id.clone(),
            head: head.clone(),
            pr: pr.into(),
            reviews: vec![],
            gate: vec![],
            gate_head: None,
            gate_fixes: vec![],
            pre_gate: vec![],
            phase: crate::run::MergeRepairPhase::Complete,
            failure: None,
        });
        state.save_under(home.path()).unwrap();
        task.start(state.id.clone());
        task.hold_machine(Some(format!("Existing PR belongs to run {};", state.id)));
        task.fresh_start = true;
        queue.put(&mut task).unwrap();
        let outbox = Outbox::at(home.path());
        if !migrated {
            let mut decision = Decision::awaiting("repair?".into());
            decision
                .accept(&format!("decision: {}", land::REPAIR))
                .unwrap();
            decision.source_answer_at = question.answered_at;
            outbox
                .enqueue(Inquiry {
                    schema: 1,
                    id: question.id.clone(),
                    task: task.id.clone(),
                    run: Some(state.id.clone()),
                    repo: task.repo.clone(),
                    source: land::APPROVAL_NODE.into(),
                    occurrence: None,
                    text: "repair".into(),
                    display: "repair".into(),
                    key: format!("question:{}", question.id),
                    evidence: None,
                    created_at: question.asked_at,
                    delivered_to: None,
                    decision: Some(decision),
                    delivery_error: None,
                    archived: false,
                })
                .unwrap();
        }
        let retire = async |lifecycle: &str, observed_head: &str| {
            replace_closed_with(&queue, home.path(), ClosedRequest { task: &task.id, run: &state.id, pr, head: &head, inquiry: &question.id, agent: "selected", actor: "cli" },
                async |state, pr, head| {
                    verify_closed(state, pr, head, &serde_json::json!({
                        "url": pr, "state": lifecycle, "headRefOid": observed_head, "headRefName": "public",
                        "baseRefName": "main", "isCrossRepository": false, "autoMergeRequest": null, "mergedAt": null,
                    }))
                }).await
        };
        if migrated {
            crate::task_chat::sweep(
                &queue,
                &crate::talk::Talks::at(home.path().join("talks")),
                &questions,
                home.path(),
            );
            let imported = outbox.get(&question.id).unwrap().decision.unwrap();
            assert_eq!(
                imported.closure,
                Some(crate::task_decision::Closure::Applied)
            );
            assert!(imported.request.is_none());
            assert!(imported.source_answer_at.is_none());
        } else {
            assert!(retire("CLOSED", &head).await.is_err());
            crate::task_chat::sync_effect_receipt(home.path(), &queue, &question);
        }
        let settled = outbox.get(&question.id).unwrap();
        assert_eq!(
            settled.decision.as_ref().unwrap().status,
            crate::task_decision::Status::Resolved
        );
        for lifecycle in ["OPEN", "MERGED", "UNKNOWN"] {
            assert!(retire(lifecycle, &head).await.is_err());
        }
        assert!(retire("CLOSED", "different").await.is_err());
        let execution = crate::driver::maintenance(home.path(), &state.id).unwrap();
        assert!(retire("CLOSED", &head).await.is_err());
        drop(execution);
        let mut uncertain = settled.clone();
        uncertain.id = "uncertain-effect".into();
        uncertain.key = "uncertain-effect".into();
        uncertain.decision = Some(Decision::awaiting("uncertain effect".into()));
        outbox.enqueue(uncertain).unwrap();
        assert!(retire("CLOSED", &head).await.is_err());
        outbox
            .update_decision("uncertain-effect", |d| d.settle("no effect"))
            .unwrap();
        let mut obsolete = settled.clone();
        obsolete.id = "obsolete-history".into();
        obsolete.key = "obsolete-history".into();
        let mut decision = Decision::awaiting("obsolete history".into());
        decision.retire("no accepted effect").unwrap();
        obsolete.decision = Some(decision);
        outbox.enqueue(obsolete).unwrap();
        let mut unresolved = RunState::load_under(&state.id, home.path()).unwrap();
        unresolved.driver_exited = false;
        unresolved.save_under(home.path()).unwrap();
        assert!(retire("CLOSED", &head).await.is_err());
        unresolved.driver_exited = true;
        unresolved.pr_publication_pending = true;
        unresolved.save_under(home.path()).unwrap();
        assert!(retire("CLOSED", &head).await.is_err());
        unresolved.pr_publication_pending = false;
        unresolved.pr_publication = Some(crate::run::PrPublication {
            previous: head.clone(),
            head: "b".repeat(40),
            branch: "public".into(),
        });
        unresolved.save_under(home.path()).unwrap();
        assert!(retire("CLOSED", &head).await.is_err());
        unresolved.pr_publication = None;
        // Match the actual landing-resume closure: the repair push succeeded,
        // but the subsequent closed PR observation bypassed synchronization.
        unresolved.status = if migrated {
            RunStatus::Ready
        } else {
            RunStatus::Blocked
        };
        unresolved.pr.as_mut().unwrap().state = "closed".into();
        unresolved.land_sync_pending = true;
        unresolved.pr_publication = Some(crate::run::PrPublication {
            previous: "b".repeat(40),
            head: head.clone(),
            branch: "public".into(),
        });
        unresolved.land_sync_target = Some("c".repeat(40));
        unresolved.save_under(home.path()).unwrap();
        assert!(retire("CLOSED", &head).await.is_err());
        unresolved.land_sync_target = None;
        unresolved.save_under(home.path()).unwrap();
        assert!(queue.get(&task.id).unwrap().replacement.is_none());
        retire("CLOSED", &head).await.unwrap();
        let queued = queue.get(&task.id).unwrap();
        let retired = RunState::load_under(&state.id, home.path()).unwrap();
        assert_eq!(queued.status, TaskStatus::Queued);
        assert_eq!(queued.attempts, task.attempts);
        assert_eq!(queued.instruction, task.instruction);
        assert_eq!(retired.status, RunStatus::Superseded);
        assert!(crate::pr_head::ensure_owner_record(&retired, None).is_err());
        assert!(crate::pr_head::ensure_owner_record(&state, Some(&retired)).is_err());
        assert_eq!(
            queued.replacement,
            retired.closed_replacement.map(|r| r.selection)
        );
        assert_eq!(outbox.get(&question.id).unwrap(), settled);
        retire("CLOSED", &head).await.unwrap();
        assert_eq!(queue.get(&task.id).unwrap().replacement, queued.replacement);
        // Simulate the run-save/task-save interruption. An identical request
        // can complete it; a different implementation selection cannot.
        queue
            .modify(&task.id, |current| {
                current.replacement = None;
                current.hold_machine(Some("interrupted retirement".into()));
                true
            })
            .unwrap();
        assert!(
            replace_closed_with(
                &queue,
                home.path(),
                ClosedRequest {
                    task: &task.id,
                    run: &state.id,
                    pr,
                    head: &head,
                    inquiry: &question.id,
                    agent: "other",
                    actor: "cli"
                },
                async |_, _, _| panic!("stale selection reached forge")
            )
            .await
            .is_err()
        );
        retire("CLOSED", &head).await.unwrap();
        assert_eq!(queue.get(&task.id).unwrap().replacement, queued.replacement);
        assert_eq!(outbox.get(&question.id).unwrap(), settled);
    }

    use super::*;

    #[test]
    fn legacy_ready_pr_recovery_keeps_original_public_branch() {
        use crate::{
            queue::{Source, Task},
            run::{Origin, PrRecord, RunState, RunStatus},
        };
        let home = tempfile::tempdir().unwrap();
        let mut task = Task::new(
            "recover".into(),
            "criteria".into(),
            home.path().into(),
            Source::Human,
        );
        let mut run = RunState::new(
            task.repo.clone(),
            "main".into(),
            "a".repeat(40),
            task.instruction.clone(),
            Config::default(),
        );
        run.origin = Some(Origin::queue(&task.id));
        run.status = RunStatus::Ready;
        let branch = run.branch_for('A');
        run.pr_head = Some(branch.clone());
        let url = "https://github.com/example/repo/pull/4";
        run.pr = Some(PrRecord {
            url: url.into(),
            number: 4,
            state: "open".into(),
            checks: "unknown".into(),
            round: 0,
            rounds: 1,
            red_at_merge: vec![],
        });
        run.save_under(home.path()).unwrap();
        task.runs.push(run.id.clone());
        assert_eq!(recovery_branch(&task, home.path(), url), branch);
        let selected = Selection {
            url: url.into(),
            branch: branch.clone(),
            head: "b".repeat(40),
            source_head: None,
            source_run: None,
            source_proof: None,
            disposition: Some(Disposition::Land),
            instruction: task.instruction.clone(),
            approved_at: jiff::Timestamp::now(),
        };
        selected.check_retained_task(&task, home.path()).unwrap();
        let mut successor = RunState::new(
            task.repo.clone(),
            "main".into(),
            "c".repeat(40),
            task.instruction.clone(),
            Config::default(),
        );
        successor.pr_recovery = Some(selected.clone());
        assert_eq!(successor.task_pr_branch().as_deref(), Some(branch.as_str()));
        task.runs.clear();
        assert!(selected.check_retained_task(&task, home.path()).is_err());
    }

    #[tokio::test]
    async fn cancelled_closed_owner_retires_only_after_exact_selection_and_stopped_driver() {
        use crate::{
            ask::{Answer, Question, Questions},
            queue::{Queue, Source, Task, TaskStatus},
            run::{LandApproval, MergeOutcome, Origin, PrRecord, RunState, RunStatus},
            task_decision::Decision,
            task_inquiry::{Inquiry, Outbox},
        };
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        git::git(repo.path(), &["init"]).await.unwrap();
        git::git(
            repo.path(),
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "source",
            ],
        )
        .await
        .unwrap();
        let sha = git::rev_parse(repo.path(), "HEAD").await.unwrap();
        let queue = Queue::at(home.path().join("queue"));
        let mut task = Task::new(
            "recover".into(),
            "criteria".into(),
            repo.path().into(),
            Source::Human,
        );
        queue.put(&mut task).unwrap();
        let mut state = RunState::new(
            repo.path().into(),
            "main".into(),
            sha.clone(),
            task.instruction.clone(),
            Config::default(),
        );
        state.origin = Some(Origin::queue(&task.id));
        state.status = RunStatus::Blocked;
        state.driver_exited = true;
        state.config.graph.land = true;
        state.merge = Some(MergeOutcome {
            mode: MergeMode::Pr,
            ok: false,
            empty: false,
            detail: "held".into(),
        });
        let old_pr = "https://github.com/example/repo/pull/1";
        state.pr = Some(PrRecord {
            url: old_pr.into(),
            number: 1,
            state: "open".into(),
            checks: "green".into(),
            round: 1,
            rounds: 1,
            red_at_merge: vec![],
        });
        let mut question = Question::new(
            state.id.clone(),
            land::APPROVAL_NODE.into(),
            "land".into(),
            "merge?".into(),
            "approval".into(),
            vec!["merge".into()],
        );
        question.merge_target = Some(crate::merge_decision::Target {
            pr: old_pr.into(),
            head: sha.clone(),
            language: "en".into(),
        });
        question.answer(Answer::Choice("merge".into())).unwrap();
        let questions = Questions::at(home.path().join("questions"));
        questions.put(&mut question).unwrap();
        state.land_approval = Some(LandApproval {
            question: question.id.clone(),
            head: sha.clone(),
        });
        state.save_under(home.path()).unwrap();
        task.start(state.id.clone());
        task.hold_machine(Some(format!("Existing PR belongs to run {};", state.id)));
        task.fresh_start = true;
        let selected = Selection {
            url: "https://github.com/example/repo/pull/2".into(),
            branch: task.publication_branch(),
            head: sha,
            source_head: None,
            source_run: None,
            source_proof: None,
            disposition: Some(Disposition::Land),
            instruction: task.instruction.clone(),
            approved_at: jiff::Timestamp::now(),
        };
        task.pr_recovery = Some(selected.clone());
        let replacement_config = home.path().join("replacement.toml");
        std::fs::write(&replacement_config, "[merge]\nremote = 'replacement'\nbase = 'trunk'\n[verify]\ngate = ['gate']\ne2e = ['test']\n").unwrap();
        task.overrides = Some(crate::queue::RunOverrides {
            config: Some(replacement_config),
            ..Default::default()
        });
        queue.put(&mut task).unwrap();
        let outbox = Outbox::at(home.path());
        let mut decision = Decision::awaiting("merge?".into());
        decision.accept("decision: merge").unwrap();
        decision.source_answer_at = question.answered_at;
        outbox
            .enqueue(Inquiry {
                schema: 1,
                id: question.id.clone(),
                task: task.id.clone(),
                run: Some(state.id.clone()),
                repo: task.repo.clone(),
                source: land::APPROVAL_NODE.into(),
                occurrence: None,
                text: "approval".into(),
                display: "approval".into(),
                key: format!("question:{}", question.id),
                evidence: None,
                created_at: question.asked_at,
                delivered_to: None,
                decision: Some(decision),
                delivery_error: None,
                archived: false,
            })
            .unwrap();
        let retire = async |lifecycle| {
            retire_closed_with(
                &queue,
                home.path(),
                &task.id,
                &state.id,
                &question.id,
                async |task, old, selection| {
                    if matches!(lifecycle, Ok(land::PrLifecycle::Closed)) {
                        let (remote, base) = replacement_target(task, selection).await?;
                        assert_eq!((remote.as_str(), base.as_str()), ("replacement", "trunk"));
                        assert_ne!(base, old.base_branch);
                    }
                    lifecycle
                },
            )
            .await
        };
        assert!(retire(Ok(land::PrLifecycle::Closed)).await.is_err());
        outbox
            .update_decision(&question.id, |d| {
                d.settle_legacy("owner cancelled obsolete approval")
            })
            .unwrap();
        for (lifecycle, diagnostic) in [
            (Ok(land::PrLifecycle::Open), "still open"),
            (Ok(land::PrLifecycle::Merged), "was merged"),
            (
                Err(anyhow::anyhow!("unknown")),
                "cannot verify old PR lifecycle",
            ),
        ] {
            let error = retire(lifecycle).await.unwrap_err();
            assert!(error.to_string().contains(diagnostic), "{error:#}");
        }
        let mut other = outbox.get(&question.id).unwrap();
        other.id = "other-decision".into();
        other.key = "question:other-decision".into();
        other.decision = Some(Decision::awaiting("another decision".into()));
        outbox.enqueue(other).unwrap();
        let error = retire(Ok(land::PrLifecycle::Closed)).await.unwrap_err();
        assert!(error.to_string().contains("other-decision"), "{error:#}");
        outbox
            .update_decision("other-decision", |d| d.settle("no effect needed"))
            .unwrap();
        let mut legacy = Question::new(
            state.id.clone(),
            "ask".into(),
            "operator".into(),
            "another question".into(),
            "still pending".into(),
            vec![],
        );
        questions.put(&mut legacy).unwrap();
        let error = retire(Ok(land::PrLifecycle::Closed)).await.unwrap_err();
        assert!(error.to_string().contains(&legacy.id), "{error:#}");
        legacy.abandon("no effect needed");
        questions.put(&mut legacy).unwrap();
        let migration = home.path().join("notifications/task-chat-migration-v1");
        std::fs::create_dir_all(&migration).unwrap();
        let journal = migration.join("state.json");
        std::fs::write(
            &journal,
            serde_json::to_vec(&serde_json::json!({
                "schema": 1, "pending": [&legacy.id], "sources": [&legacy.id]
            }))
            .unwrap(),
        )
        .unwrap();
        let error = retire(Ok(land::PrLifecycle::Closed)).await.unwrap_err();
        assert!(error.to_string().contains(&legacy.id), "{error:#}");
        std::fs::write(
            &journal,
            serde_json::to_vec(&serde_json::json!({
                "schema": 1, "pending": [], "sources": [&legacy.id]
            }))
            .unwrap(),
        )
        .unwrap();
        let held = crate::driver::maintenance(home.path(), &state.id).unwrap();
        assert!(retire(Ok(land::PrLifecycle::Closed)).await.is_err());
        drop(held);
        assert_eq!(
            RunState::load_under(&state.id, home.path()).unwrap().status,
            RunStatus::Blocked
        );
        let owner = crate::daemon::public_resume_owner(home.path(), &task.runs, &task.repo)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(owner.id, state.id);
        retire(Ok(land::PrLifecycle::Closed)).await.unwrap();
        let retired = RunState::load_under(&state.id, home.path()).unwrap();
        assert_eq!(retired.status, RunStatus::Superseded);
        assert_eq!(retired.pr.as_ref().unwrap().state, "closed");
        assert!(!crate::handover::landing_checkpoint(&retired));
        assert!(
            crate::daemon::public_resume_owner(home.path(), &task.runs, &task.repo)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            questions
                .read_history(&question.id)
                .unwrap()
                .resolution()
                .as_deref(),
            Some("merge")
        );
        assert!(
            questions
                .get_for_effects(&question.id)
                .unwrap()
                .resolution()
                .is_none()
        );
        let queued = queue.get(&task.id).unwrap();
        assert_eq!(queued.status, TaskStatus::Queued);
        assert!(queued.fresh_start);
        assert_eq!(queued.pr_recovery.as_ref(), Some(&selected));
        assert_eq!(queued.attempts, task.attempts);
        retire(Ok(land::PrLifecycle::Closed)).await.unwrap();
        assert_eq!(
            RunState::load_under(&state.id, home.path())
                .unwrap()
                .closed_pr_retirement,
            retired.closed_pr_retirement
        );
    }

    #[test]
    fn recovery_uses_resolved_layers_and_preserves_unrelated_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine.toml");
        let repo = dir.path().join("repository.toml");
        std::fs::write(&machine, "[verify]\ngate = ['documented gate']\ne2e = ['real checks']\n[graph]\nland = false\nland_approval = false\n").unwrap();
        std::fs::write(&repo, "[merge]\nmode = 'none'\nbase = 'trunk'\n").unwrap();
        let mut config = Config::load_layers(&[machine, repo]).unwrap();
        let overrides = crate::queue::RunOverrides {
            merge: Some("none".into()),
            reviewers: Some(2),
            ..Default::default()
        };
        overrides.apply(&mut config);
        let mut selection = Selection {
            url: "url".into(),
            branch: "magi/task-t".into(),
            head: "a".repeat(40),
            source_head: None,
            source_run: None,
            source_proof: None,
            disposition: Some(Disposition::Land),
            instruction: "criteria".into(),
            approved_at: jiff::Timestamp::now(),
        };
        selection.configure(&mut config).unwrap();
        assert_eq!(config.merge.mode, MergeMode::Pr);
        assert_eq!(config.graph.reviewers, 2);
        assert_eq!(config.merge.base.as_deref(), Some("trunk"));
        assert_eq!(config.verify.gate, ["documented gate"]);
        assert_eq!(config.verify.e2e, ["real checks"]);
        assert!(config.graph.land && config.graph.land_approval);
        let explicit = dir.path().join("explicit.toml");
        std::fs::write(&explicit, "[merge]\nbase = 'other'\n").unwrap();
        let (mut replacement, paths) = Config::discover(dir.path(), Some(&explicit)).unwrap();
        assert_eq!(paths, [explicit]);
        assert!(
            selection
                .configure(&mut replacement)
                .unwrap_err()
                .to_string()
                .contains("verify.gate")
        );
        replacement.verify.gate = vec![" ".into()];
        assert!(selection.configure(&mut replacement).is_err());
        selection.disposition = Some(Disposition::Review);
        selection.configure(&mut replacement).unwrap();
        assert_eq!(replacement.merge.mode, MergeMode::None);
        assert!(!replacement.graph.land);
    }

    #[test]
    fn selected_source_requires_the_same_fetch_and_push_repository() {
        for remote in [
            "https://example.test/team/project.git",
            "git@example.test:team/project.git",
            "ssh://git@example.test/team/project.git",
        ] {
            assert_eq!(
                remote_slug(remote).as_deref(),
                Some("example.test/team/project")
            );
        }
        assert!(remote_slug("/tmp/another.git").is_none());
        assert!(
            land::ensure_same_repo(
                &remote_slug("git@example.test:team/other.git").unwrap(),
                "example.test/team/project"
            )
            .is_err()
        );
        assert!(
            land::ensure_same_repo(
                &remote_slug("git@other.test:team/project.git").unwrap(),
                "example.test/team/project"
            )
            .is_err()
        );
    }

    #[test]
    fn selected_head_refuses_moved_or_foreign_public_heads() {
        let raw = r#"{"headRefName":"magi/task-t","headRefOid":"aaa","baseRefName":"main","state":"OPEN","isCrossRepository":false}"#;
        assert!(validate_view(raw, "magi/task-t", "main", "aaa").is_ok());
        assert!(validate_view(raw, "magi/task-t", "main", "bbb").is_err());
        assert!(validate_view(raw, "magi/task-other", "main", "aaa").is_err());
        assert!(validate_view(raw, "magi/task-t", "other", "aaa").is_err());
        assert!(
            validate_view(&raw.replace("false", "true"), "magi/task-t", "main", "aaa").is_err()
        );
        assert!(
            validate_view(&raw.replace("OPEN", "CLOSED"), "magi/task-t", "main", "aaa").is_err()
        );
    }

    #[test]
    fn selected_head_is_bound_to_authored_criteria_and_task() {
        let selected = Selection {
            url: "url".into(),
            branch: "magi/task-t".into(),
            head: "a".repeat(40),
            source_head: None,
            source_run: None,
            source_proof: None,
            disposition: Some(Disposition::Review),
            instruction: "approved".into(),
            approved_at: jiff::Timestamp::now(),
        };
        assert!(selected.check_task("t", "approved").is_ok());
        assert!(
            selected
                .check_task("t", "prose mentioning another candidate")
                .is_err()
        );
        assert!(selected.check_task("other", "approved").is_err());
        assert!(selected.check_task_assignment("t", "approved", 2).is_err());
        let mut reassigned = selected;
        reassigned.branch = "magi/task-t-assignment-2".into();
        assert!(reassigned.check_task_assignment("t", "approved", 2).is_ok());
        assert!(
            reassigned
                .check_task_assignment("t", "approved", 1)
                .is_err()
        );
        assert!(reassigned.check_task("t", "approved").is_err());
    }

    fn fake_recovery_gh(
        dir: &Path,
        name: &str,
        list: (&str, &str, i32),
        view: (&str, &str, i32),
    ) -> std::path::PathBuf {
        let list_out = dir.join(format!("{name}-list.stdout"));
        let list_err = dir.join(format!("{name}-list.stderr"));
        let view_out = dir.join(format!("{name}-view.stdout"));
        let view_err = dir.join(format!("{name}-view.stderr"));
        std::fs::write(&list_out, list.0).unwrap();
        std::fs::write(&list_err, list.1).unwrap();
        std::fs::write(&view_out, view.0).unwrap();
        std::fs::write(&view_err, view.1).unwrap();
        #[cfg(windows)]
        {
            let script = dir.join(format!("{name}.cmd"));
            let mut body = String::from("@echo off\r\n");
            body.push_str("if \"%~1 %~2\"==\"pr list\" (\r\n");
            if !list.0.is_empty() {
                body.push_str(&format!("  type \"{}\"\r\n", list_out.display()));
            }
            if !list.1.is_empty() {
                body.push_str(&format!("  type \"{}\" 1>&2\r\n", list_err.display()));
            }
            body.push_str(&format!("  exit /b {}\r\n)\r\n", list.2));
            body.push_str("if \"%~1 %~2\"==\"pr view\" (\r\n");
            if !view.0.is_empty() {
                body.push_str(&format!("  type \"{}\"\r\n", view_out.display()));
            }
            if !view.1.is_empty() {
                body.push_str(&format!("  type \"{}\" 1>&2\r\n", view_err.display()));
            }
            body.push_str(&format!("  exit /b {}\r\n)\r\n", view.2));
            body.push_str("exit /b 1\r\n");
            std::fs::write(&script, body).unwrap();
            script
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let quote = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));
            let script = dir.join(name);
            let emit = |out: &Path, err: &Path, has_out: bool, has_err: bool, code: i32| {
                let mut s = String::new();
                if has_out {
                    s.push_str(&format!("cat {}; ", quote(out)));
                }
                if has_err {
                    s.push_str(&format!("cat {} >&2; ", quote(err)));
                }
                s.push_str(&format!("exit {code}"));
                s
            };
            let body = format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n  'pr list') {} ;;\n  'pr view') {} ;;\n  *) exit 1 ;;\nesac\n",
                emit(
                    &list_out,
                    &list_err,
                    !list.0.is_empty(),
                    !list.1.is_empty(),
                    list.2
                ),
                emit(
                    &view_out,
                    &view_err,
                    !view.0.is_empty(),
                    !view.1.is_empty(),
                    view.2
                ),
            );
            let status = std::process::Command::new("sh")
                .args(["-c", "printf '%s' \"$2\" > \"$1\"", "fixture"])
                .arg(&script)
                .arg(&body)
                .status()
                .unwrap();
            assert!(status.success());
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            script
        }
    }

    #[tokio::test]
    async fn verify_forge_separates_json_stdout_from_stderr_hints_and_keeps_strict_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "a".repeat(40);
        let selected = Selection {
            url: "https://github.com/example/repo/pull/1".into(),
            branch: "magi/task-t".into(),
            head: sha.clone(),
            source_head: None,
            source_run: None,
            source_proof: None,
            disposition: Some(Disposition::Land),
            instruction: "approved".into(),
            approved_at: jiff::Timestamp::now(),
        };
        let hint = "To listen to events, run: gh pr view --web\n";
        let list_json = r#"[{"number":1,"url":"https://github.com/example/repo/pull/1","title":"feat: recovered","baseRefName":"main","isCrossRepository":false}]"#;
        let view_json = format!(
            r#"{{"headRefName":"magi/task-t","headRefOid":"{sha}","baseRefName":"main","state":"OPEN","isCrossRepository":false}}"#
        );

        // Appending the stderr hint to stdout (pre-fix bug) still fails strictly.
        let concatenated = format!("{view_json}\n{hint}");
        let strict_err = validate_view(&concatenated, &selected.branch, "main", &sha).unwrap_err();
        assert!(
            format!("{strict_err:#}").contains("trailing characters"),
            "{strict_err:#}"
        );

        // Valid JSON stdout + nonempty stderr hint on both pr list and pr view succeeds.
        let ok_gh = fake_recovery_gh(
            tmp.path(),
            "ok",
            (&format!("{list_json}\n"), hint, 0),
            (&format!("{view_json}\n"), hint, 0),
        );
        selected
            .verify_forge_with(&ok_gh, tmp.path(), "main", &sha)
            .await
            .unwrap();

        // Malformed stdout still fails strict parsing.
        let malformed_gh = fake_recovery_gh(
            tmp.path(),
            "malformed",
            (&format!("{list_json}\n"), "", 0),
            (&format!("{view_json}\ntrailing text\n"), "", 0),
        );
        let err = selected
            .verify_forge_with(&malformed_gh, tmp.path(), "main", &sha)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("trailing characters"),
            "{err:#}"
        );

        // Empty stdout + nonempty stderr on exit 0 never falls back to stderr.
        let empty_gh = fake_recovery_gh(
            tmp.path(),
            "empty",
            (&format!("{list_json}\n"), "", 0),
            ("", hint, 0),
        );
        assert!(
            selected
                .verify_forge_with(&empty_gh, tmp.path(), "main", &sha)
                .await
                .is_err()
        );

        // Failed gh invocation with valid JSON stdout preserves stderr diagnostics.
        let failed_gh = fake_recovery_gh(
            tmp.path(),
            "failed",
            (&format!("{list_json}\n"), "", 0),
            (
                &format!("{view_json}\n"),
                "gh: authentication required\n",
                1,
            ),
        );
        let err = selected
            .verify_forge_with(&failed_gh, tmp.path(), "main", &sha)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("authentication required"), "{err}");

        // Ownership and head guards remain strict when stderr hints are present.
        assert!(
            selected
                .verify_forge_with(&ok_gh, tmp.path(), "main", &"b".repeat(40))
                .await
                .unwrap_err()
                .to_string()
                .contains("moved")
        );
        let wrong_branch_gh = fake_recovery_gh(
            tmp.path(),
            "wrong-branch",
            (&format!("{list_json}\n"), hint, 0),
            (
                &format!(
                    r#"{{"headRefName":"magi/task-other","headRefOid":"{sha}","baseRefName":"main","state":"OPEN","isCrossRepository":false}}"#
                ),
                hint,
                0,
            ),
        );
        assert!(
            selected
                .verify_forge_with(&wrong_branch_gh, tmp.path(), "main", &sha)
                .await
                .unwrap_err()
                .to_string()
                .contains("ownership or base changed")
        );
        let fork_gh = fake_recovery_gh(
            tmp.path(),
            "fork",
            (&format!("{list_json}\n"), hint, 0),
            (
                &format!(
                    r#"{{"headRefName":"magi/task-t","headRefOid":"{sha}","baseRefName":"main","state":"OPEN","isCrossRepository":true}}"#
                ),
                hint,
                0,
            ),
        );
        assert!(
            selected
                .verify_forge_with(&fork_gh, tmp.path(), "main", &sha)
                .await
                .unwrap_err()
                .to_string()
                .contains("ownership or base changed")
        );
    }
}
