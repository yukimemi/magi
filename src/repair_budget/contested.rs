//! Recovery of a failed contested-PR repair (`fix findings and re-review`) on
//! its retained head. The failed repair and its decision stay as they are; a
//! `merge-repair` grant is the one explicit, bounded continuation.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use super::{Applied, ContestedRepair, Kind, Phase, Request, head_and_public};
use crate::run::{CommandOutcome, E2eStatus, MergeRepair, MergeRepairPhase, RunState};

/// The last merge repair is unfinished: neither `Complete` nor a `Failed` one
/// that a later successful `merge-repair` recovery resolved. The failed record
/// itself is never rewritten.
pub(crate) fn merge_repair_open(state: &RunState) -> bool {
    state.merge_repairs.last().is_some_and(|repair| {
        repair.phase != MergeRepairPhase::Complete && !repair_recovered(state, repair)
    })
}

pub(super) fn repair_recovered(state: &RunState, repair: &MergeRepair) -> bool {
    repair.phase == MergeRepairPhase::Failed
        && state.repair_grants.iter().any(|grant| {
            grant.receipt.request.kind == Kind::MergeRepair
                && grant.receipt.request.run == state.id
                && grant.phase == Phase::Complete
                && grant.succeeded
                && grant
                    .receipt
                    .contested
                    .as_ref()
                    .is_some_and(|c| c.question == repair.question && c.pr == repair.pr)
        })
}

/// Failed, non-infrastructure gate outcomes recorded for exactly `head`.
pub(crate) fn gate_failure_at<'a>(state: &'a RunState, head: &str) -> Vec<&'a CommandOutcome> {
    if state.gate_ran
        && state.gate_head.as_deref() == Some(head)
        && crate::graph::gate_fixable(&state.gate)
    {
        state.gate.iter().filter(|o| !o.ok()).collect()
    } else {
        Vec::new()
    }
}

/// Derive the evidence a `merge-repair` grant is allowed to act on. Every
/// unreadable, missing or changed fact refuses; nothing is inferred.
pub(super) fn contested_evidence(
    home: &Path,
    state: &RunState,
    request: &Request,
) -> Result<ContestedRepair> {
    let repair = state
        .merge_repairs
        .last()
        .filter(|r| r.phase == MergeRepairPhase::Failed)
        .context(
            "merge-repair recovery refused: the last contested repair is not in the Failed state",
        )?;
    ensure!(
        merge_repair_open(state),
        "merge-repair recovery refused: this failed repair was already recovered; the next step is a fresh owner landing decision"
    );
    let failure = repair.failure.clone().context(
        "merge-repair recovery refused: the failed repair recorded no failure; inspect the run before recovery",
    )?;
    ensure!(
        state.resource_block.is_none() && !state.parked,
        "merge-repair recovery refused: the run is stopped for a resource or parked, not for a settled repair failure"
    );
    let questions = crate::ask::Questions::at(home.join("questions"))
        .snapshot()
        .context("merge-repair recovery refused: cannot read the original decision")?;
    let decision = questions
        .iter()
        .find(|q| q.id == repair.question)
        .context("merge-repair recovery refused: the original repair decision is missing")?;
    ensure!(
        decision.run == state.id
            && decision.status == crate::ask::QuestionStatus::Answered
            && crate::land::approval(decision.resolution().as_deref())
                == crate::land::Approval::Repair,
        "merge-repair recovery refused: the failed repair does not belong to an answered `fix findings and re-review` decision of this run"
    );
    let pr = state.pr.as_ref().filter(|pr| pr.url == repair.pr).context(
        "merge-repair recovery refused: the run no longer owns the repaired pull request",
    )?;
    let published = state
        .pr_pushed_head
        .clone()
        .context("merge-repair recovery refused: the published pull request head is unknown")?;
    let last = state
        .reviews
        .last()
        .context("merge-repair recovery refused: no review evidence of the failed repair")?;
    let findings = !last.clean && last.blocking > 0;
    let e2e = last.e2e_status() == E2eStatus::Failed && crate::graph::gate_fixable(&last.e2e);
    let gate = !gate_failure_at(state, &request.head).is_empty();
    ensure!(
        findings || e2e || gate,
        "merge-repair recovery refused: no unresolved blocking finding or confirmed verification failure is recorded for the retained head; an unknown or infrastructure failure needs a plain review or a new owner decision"
    );
    let digest = Sha256::digest(serde_json::to_vec(&(
        repair,
        last,
        &state.gate,
        &state.gate_head,
        &state.head_e2e,
        &request.head,
        &published,
    ))?)
    .iter()
    .map(|b| format!("{b:02x}"))
    .collect();
    Ok(ContestedRepair {
        question: repair.question.clone(),
        failure,
        pr: pr.url.clone(),
        review_round: last.round,
        reviewed_head: last.head.clone(),
        retained_head: request.head.clone(),
        published_head: published,
        digest,
    })
}

/// Revalidate an unspent `merge-repair` grant immediately before reserving its attempt.
pub(crate) async fn verify_initial_contested_grant(
    home: &Path,
    state: &RunState,
    grant: &Applied,
) -> Result<()> {
    ensure!(
        grant.receipt.request.kind == Kind::MergeRepair
            && grant.phase == Phase::Pending
            && grant.spent == 0
            && grant.head == grant.receipt.request.head,
        "repair grant refused: unexpected initial merge-repair grant state"
    );
    ensure!(
        Some(contested_evidence(home, state, &grant.receipt.request)?) == grant.receipt.contested,
        "repair grant held: failed contested-repair evidence changed after acceptance"
    );
    head_and_public(state, &grant.receipt.request.head).await
}
